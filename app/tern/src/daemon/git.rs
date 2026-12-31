//! Git sessions' payloads ([`super::wire::Request::Git`],
//! [`super::wire::Reply::Git`]): JSON, so that the wire stays independent of
//! the git engine's types.
//!
//! A window's repository on a remote host runs in a
//! [`stencil_git::worker::Worker`] on that host's daemon: the window finds
//! the worktree ([`GitRequest::Find`]), starts the engine
//! ([`GitRequest::Open`]), hands it jobs ([`GitRequest::Job`]) under tickets
//! it numbers itself and hears their events ([`GitReply::Event`]). From
//! [`super::wire::GIT_HOST_LEVEL`] on, the host also creates repositories
//! ([`GitRequest::Create`]) and fetches authors' avatars
//! ([`GitRequest::Avatar`]); from [`super::wire::GITHUB_REPO_LEVEL`] on, it
//! names a checkout's github.com repository ([`GitRequest::GitHub`]); from
//! [`super::wire::GIT_REMOTES_LEVEL`] on, the remotes of many
//! ([`GitRequest::Remotes`]).

use serde::{Deserialize, Serialize};
use stencil_git::{
	Encoding, GitConfig,
	model::RefVisibility,
	ops::{Op, StashVerb},
	worker::{Event, Job},
};

use crate::github::Repo;

/// What a window asks a git session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GitRequest {
	/// Replace the connection's visible directories (empty stops the watch).
	/// Answered by [`GitReply::Summaries`] under this request's id.
	Watch(Vec<String>),
	/// Find the worktree holding `dir` (answered by [`GitReply::Found`]).
	Find {
		/// The directory, as the host spells it.
		dir:    String,
		/// Call settings.
		config: GitConfig,
	},
	/// Start the engine of the repository at worktree root `root` (a live
	/// session's engine is replaced) and run `Job::Open` as `ticket`.
	Open {
		/// The worktree root on the host.
		root:       String,
		/// Call settings.
		config:     GitConfig,
		/// The ticket of its `Job::Open`.
		ticket:     u64,
		/// Commits its snapshots read until a `Job::Snapshot` says
		/// otherwise (a reopened engine keeps the history paged in).
		limit:      usize,
		/// The refs the graph shows and the branch it pins (daemons below
		/// [`super::wire::GIT_DESKTOP_LEVEL`] ignore it).
		#[serde(default, skip_serializing_if = "RefVisibility::is_default")]
		visibility: RefVisibility,
	},
	/// Run `job` as `ticket`.
	Job {
		/// The ticket its events carry.
		ticket: u64,
		/// The job.
		job:    Job,
	},
	/// End the session (its engine stops).
	Close,
	/// Create a repository there (answered by [`GitReply::Created`])
	/// [`super::wire::GIT_HOST_LEVEL`].
	Create {
		/// What to create.
		how:    Create,
		/// Call settings.
		config: GitConfig,
	},
	/// Fetch `email`'s avatar there (answered by [`GitReply::Avatar`] when
	/// found; misses are never answered) [`super::wire::GIT_HOST_LEVEL`].
	Avatar {
		/// The author's email.
		email:  String,
		/// The `(owner, repo)` of the repository's github.com remote.
		github: Option<(String, String)>,
	},
	/// Name the github.com repository of the checkout holding `dir`
	/// (answered by [`GitReply::GitHub`]) [`super::wire::GITHUB_REPO_LEVEL`].
	GitHub {
		/// The directory, as the host spells it.
		dir: String,
	},
	/// Name the repositories these directories, as the host spells them, are
	/// checkouts of (answered by [`GitReply::Remotes`])
	/// [`super::wire::GIT_REMOTES_LEVEL`].
	Remotes(Vec<String>),
}

impl GitRequest {
	/// `self` as daemons below [`super::wire::GIT_DESKTOP_LEVEL`] read it, when
	/// they would drop it as it is: they know two text encodings, and a stash
	/// by its place in the list.
	pub fn for_early(&self) -> Option<Self> {
		let mut request = match self {
			Self::Find { config, .. }
			| Self::Open { config, .. }
			| Self::Create { config, .. }
			| Self::Job { job: Job::Configure(config), .. }
				if !matches!(config.encoding, Encoding::Utf8 | Encoding::Latin1) =>
			{
				self.clone()
			},
			Self::Job { ticket, job: Job::Op(Op::StashEntry { verb, index, .. }) } => {
				let op = match verb {
					StashVerb::Pop => Op::StashPop(*index),
					StashVerb::Apply => Op::StashApply(*index),
					StashVerb::Drop => Op::StashDrop(*index),
				};
				return Some(Self::Job { ticket: *ticket, job: Job::Op(op) });
			},
			_ => return None,
		};
		if let Self::Find { config, .. }
		| Self::Open { config, .. }
		| Self::Create { config, .. }
		| Self::Job { job: Job::Configure(config), .. } = &mut request
		{
			config.encoding = match config.encoding {
				Encoding::Windows1252 => Encoding::Latin1,
				_ => Encoding::Utf8,
			};
		}
		Some(request)
	}
}

/// A repository to create on the host ([`GitRequest::Create`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Create {
	/// `git init` in `dir` (made if missing) on branch `branch`.
	Init {
		/// The directory, as the host spells it.
		dir:    String,
		/// The initial branch (git's default when empty).
		branch: String,
	},
	/// `git clone [--depth <n>] url dest`.
	Clone {
		/// What to clone.
		url:   String,
		/// Where to, as the host spells it.
		dest:  String,
		/// How many commits of history to fetch (all when `None`), from
		/// [`super::wire::GIT_DESKTOP_LEVEL`] on.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		depth: Option<u32>,
	},
}

impl From<stencil_git::repos::Create> for Create {
	fn from(how: stencil_git::repos::Create) -> Self {
		use stencil_files::proto::path_string;
		match how {
			stencil_git::repos::Create::Init { dir, branch } => {
				Self::Init { dir: path_string(&dir), branch }
			},
			stencil_git::repos::Create::Clone { url, dest, depth } => {
				Self::Clone { url, dest: path_string(&dest), depth }
			},
		}
	}
}

impl From<Create> for stencil_git::repos::Create {
	fn from(how: Create) -> Self {
		match how {
			Create::Init { dir, branch } => Self::Init { dir: dir.into(), branch },
			Create::Clone { url, dest, depth } => Self::Clone { url, dest: dest.into(), depth },
		}
	}
}

/// What a git session reports.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
	not(target_pointer_width = "32"),
	expect(
		clippy::large_enum_variant,
		reason = "a short-lived wire reply, encoded or matched as soon as it is built"
	)
)]
pub enum GitReply {
	/// The current git summaries in [`GitRequest::Watch`] order, on change.
	Summaries(Vec<Option<stencil_vcs::WorktreeSummary>>),
	/// The worktree root on the host, or why there is none.
	Found(Result<String, String>),
	/// An event of the job `ticket`.
	Event {
		/// The job's ticket.
		ticket: u64,
		/// The event.
		event:  Event,
	},
	/// The new worktree's root on the host, or why there is none.
	Created(Result<String, String>),
	/// An avatar fetched there.
	Avatar {
		/// The email, as asked.
		email:  String,
		/// The picture.
		avatar: stencil_git::avatars::Avatar,
	},
	/// The checkout's github.com repository (`None`: no checkout there, or
	/// none of its remotes is on github.com), or why the host did not look.
	GitHub(Result<Option<Repo>, String>),
	/// Each directory's [`stencil_git::forge::remote_at`], as asked: never
	/// an address, which may hold a token. Short when the host did not look.
	Remotes(Vec<Option<String>>),
}

#[cfg(test)]
mod tests {
	use stencil_git::ops::Op;

	use super::*;

	#[test]
	fn payloads_round_trip_as_json() {
		let requests = [
			GitRequest::Find { dir: String::from("/srv/x"), config: GitConfig::default() },
			GitRequest::Open {
				root:       String::from("/srv/x"),
				config:     GitConfig::default(),
				ticket:     1,
				limit:      800,
				visibility: RefVisibility::default(),
			},
			GitRequest::Open {
				root:       String::from("/srv/y"),
				config:     GitConfig::default(),
				ticket:     2,
				limit:      500,
				visibility: RefVisibility {
					exclude_tags: true,
					pinned_branch: Some(String::from("refs/heads/main")),
					..RefVisibility::default()
				},
			},
			GitRequest::Job { ticket: 2, job: Job::Refresh },
			GitRequest::Close,
			GitRequest::Create {
				how:    Create::Init { dir: String::from("~/new"), branch: String::from("main") },
				config: GitConfig::default(),
			},
			GitRequest::Create {
				how:    Create::Clone {
					url:   String::from("https://example.com/r.git"),
					dest:  String::from("/srv/r"),
					depth: None,
				},
				config: GitConfig::default(),
			},
			GitRequest::Avatar {
				email:  String::from("a@example.com"),
				github: Some((String::from("o"), String::from("r"))),
			},
			GitRequest::GitHub { dir: String::from("/srv/x") },
			GitRequest::Remotes(vec![String::from("/srv/x"), String::from("~/y")]),
		];
		for request in requests {
			let json = serde_json::to_string(&request).expect("encode");
			assert_eq!(serde_json::from_str::<GitRequest>(&json).expect("decode"), request);
		}
		let replies = [
			GitReply::Found(Ok(String::from("/srv/x"))),
			GitReply::Found(Err(String::from("not a repository"))),
			GitReply::Event {
				ticket: 3,
				event:  Event::Done { op: Op::StageAll, result: Err(String::from("no")) },
			},
			GitReply::Created(Ok(String::from("/srv/new"))),
			GitReply::Created(Err(String::from("exists"))),
			GitReply::Avatar {
				email:  String::from("a@example.com"),
				avatar: stencil_git::avatars::Avatar {
					width:  1,
					height: 1,
					pixels: vec![stencil_color::PremulRgba8([1, 2, 3, 255])],
				},
			},
			GitReply::GitHub(Ok(Some(Repo::new("o", "r")))),
			GitReply::GitHub(Ok(None)),
			GitReply::GitHub(Err(String::from("busy"))),
			GitReply::Remotes(vec![Some(String::from("github.com/o/r")), None]),
		];
		for reply in replies {
			let json = serde_json::to_string(&reply).expect("encode");
			assert_eq!(serde_json::from_str::<GitReply>(&json).expect("decode"), reply);
		}
	}
}

//! The `gh` calls GitHub blocks make: what they read ([`Query`], answered
//! as [`Data`] by [`fetch`]) and what they change ([`Act`], run by [`act`]).
//!
//! Reads go through `gh pr view` / `gh issue view` (`--json`), `gh run view
//! --log`, `gh pr diff` and `gh api` (GraphQL searches for the lists, REST
//! for timelines, review comments, runs and jobs), always with `-R
//! owner/name`; changes through `gh pr …`, `gh issue …` and `gh run …`.
//! `gh` runs in the user's own environment ([`stencil_login::env`]), from
//! the temporary folder (so no checkout's branches are touched), never
//! prompting. On Windows, when `gh` is not installed natively, it falls back
//! to `gh` inside the default WSL distribution's login shell.
//!
//! Headless sessions read the same answers from fixture files instead
//! ([`Source::Fixtures`]): `<dir>/<owner>/<name>/<file>`, each file what
//! `gh` printed for one call (the names are on each call below).

use std::path::PathBuf;

use serde::Deserialize;

use super::{
	diff::{self, FileDiff},
	model::{
		Artifact, Event, Found, Issue, Item, Job, JobLog, Pull, RepoInfo, ReviewComment, RunDetail,
		Runs, Workflow,
	},
	target::{Repo, RunFilter, State},
};

/// The fields of `gh pr view --json` a pull request page reads
/// ([`Pull`]).
pub const PULL_FIELDS: &str =
	"number,title,state,isDraft,author,baseRefName,headRefName,headRefOid,headRepositoryOwner,\
	 headRepository,isCrossRepository,mergeStateStatus,mergeable,reviewDecision,createdAt,\
	 updatedAt,closedAt,mergedAt,mergedBy,labels,assignees,reviewRequests,milestone,url,body,\
	 additions,deletions,changedFiles,files,commits,comments,reviews,latestReviews,\
	 statusCheckRollup,closingIssuesReferences,reactionGroups,autoMergeRequest,projectItems,\
	 maintainerCanModify";

/// The fields of `gh issue view --json` an issue page reads ([`Issue`]).
pub const ISSUE_FIELDS: &str =
	"number,title,state,stateReason,author,createdAt,updatedAt,closedAt,labels,assignees,milestone,\
	 url,body,comments,reactionGroups,closedByPullRequestsReferences,isPinned,projectItems";

/// How many items a list page holds.
pub const PAGE: u32 = 30;

/// One thing a GitHub block asks GitHub.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Query {
	/// The repository as the signed-in user sees it ([`RepoInfo`]):
	/// `repo.json`.
	Repo(Repo),
	/// A page of pull requests or issues ([`Found`]): `pulls-<state>.json`
	/// or `issues-<state>.json` (GraphQL).
	Search {
		/// The repository.
		repo:  Repo,
		/// Pull requests, else issues.
		pulls: bool,
		/// Which ones, by state.
		state: State,
		/// More search terms.
		query: String,
		/// The cursor of the page wanted; `None`: the first.
		after: Option<String>,
	},
	/// A pull request ([`Pull`]): `pull-<n>.json`.
	Pull(Repo, u64),
	/// An issue ([`Issue`]): `issue-<n>.json`.
	Issue(Repo, u64),
	/// An issue's or pull request's timeline (`Vec<Event>`):
	/// `timeline-<n>.json`.
	Timeline(Repo, u64),
	/// A pull request's comments on its diff (`Vec<ReviewComment>`):
	/// `review-comments-<n>.json`.
	ReviewComments(Repo, u64),
	/// A pull request's diff (`Vec<FileDiff>`): `pull-<n>.diff`.
	Diff(Repo, u64),
	/// A file's text at a commit (`String`): `contents/<path>`.
	File {
		/// The repository.
		repo: Repo,
		/// The file.
		path: String,
		/// The commit.
		at:   String,
	},
	/// A page of runs, from 1 ([`Runs`]): `runs.json`.
	Runs(Repo, RunFilter, u32),
	/// The repository's workflows (`Vec<Workflow>`): `workflows.json`.
	Workflows(Repo),
	/// A run with its jobs, artifacts and annotations ([`RunDetail`]):
	/// `run-<id>.json`, `run-<id>-jobs.json`, `run-<id>-artifacts.json`,
	/// `annotations-<job>.json`.
	Run(Repo, u64),
	/// A job's log ([`JobLog`]): `log-<job>.txt`.
	Log {
		/// The repository.
		repo: Repo,
		/// The job's run.
		run:  u64,
		/// The job.
		job:  u64,
	},
}

impl Query {
	/// Its repository.
	pub const fn repo(&self) -> &Repo {
		match self {
			Self::Repo(repo)
			| Self::Search { repo, .. }
			| Self::Pull(repo, _)
			| Self::Issue(repo, _)
			| Self::Timeline(repo, _)
			| Self::ReviewComments(repo, _)
			| Self::Diff(repo, _)
			| Self::Runs(repo, ..)
			| Self::Workflows(repo)
			| Self::Run(repo, _)
			| Self::File { repo, .. }
			| Self::Log { repo, .. } => repo,
		}
	}
}

/// What GitHub answered a [`Query`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Data {
	/// [`Query::Repo`].
	Repo(RepoInfo),
	/// [`Query::Search`].
	Found(Found),
	/// [`Query::Pull`].
	Pull(Box<Pull>),
	/// [`Query::Issue`].
	Issue(Box<Issue>),
	/// [`Query::Timeline`].
	Timeline(Vec<Event>),
	/// [`Query::ReviewComments`].
	ReviewComments(Vec<ReviewComment>),
	/// [`Query::Diff`].
	Diff(Vec<FileDiff>),
	/// [`Query::File`].
	File(String),
	/// [`Query::Runs`].
	Runs(Runs),
	/// [`Query::Workflows`].
	Workflows(Vec<Workflow>),
	/// [`Query::Run`].
	Run(Box<RunDetail>),
	/// [`Query::Log`].
	Log(JobLog),
}

/// A type one [`Data`] variant holds, for typed reads
/// ([`super::GitHub::get`]).
pub trait Answer {
	/// The value, when `data` holds this type.
	fn of(data: &Data) -> Option<&Self>;
}

/// Implements [`Answer`] for each `Type => Variant`.
macro_rules! answers {
	($($ty:ty => $variant:ident),* $(,)?) => {$(
		impl Answer for $ty {
			fn of(data: &Data) -> Option<&Self> {
				match data {
					Data::$variant(value) => Some(value),
					_ => None,
				}
			}
		}
	)*};
}

answers! {
	RepoInfo => Repo,
	Found => Found,
	Pull => Pull,
	Issue => Issue,
	Vec<Event> => Timeline,
	Vec<ReviewComment> => ReviewComments,
	Vec<FileDiff> => Diff,
	String => File,
	Runs => Runs,
	Vec<Workflow> => Workflows,
	RunDetail => Run,
	JobLog => Log,
}

/// A review's verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Verdict {
	/// Approve.
	Approve,
	/// Request changes.
	RequestChanges,
	/// Comment only.
	Comment,
}

/// How a pull request merges.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MergeMethod {
	/// A merge commit.
	Merge,
	/// One squashed commit.
	Squash,
	/// Its commits rebased onto the base.
	Rebase,
}

/// Why an issue closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CloseReason {
	/// Done.
	Completed,
	/// Won't be done.
	NotPlanned,
}

/// One change to a pull request's or issue's metadata.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Edit {
	/// Retitle it.
	Title(String),
	/// Add a label.
	AddLabel(String),
	/// Remove a label.
	RemoveLabel(String),
	/// Assign someone (`@me`: the signed-in user).
	AddAssignee(String),
	/// Unassign someone.
	RemoveAssignee(String),
	/// Ask someone for a review (pull requests).
	AddReviewer(String),
	/// Withdraw a review request (pull requests).
	RemoveReviewer(String),
}

/// One change a GitHub block makes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Act {
	/// Comments on an issue or pull request.
	Comment {
		/// The repository.
		repo:   Repo,
		/// The number.
		number: u64,
		/// A pull request (else an issue).
		pull:   bool,
		/// The Markdown.
		body:   String,
	},
	/// Reviews a pull request.
	Review {
		/// The repository.
		repo:    Repo,
		/// The number.
		number:  u64,
		/// The verdict.
		verdict: Verdict,
		/// The summary (may be empty for an approval).
		body:    String,
	},
	/// Merges a pull request, or enables auto-merge.
	Merge {
		/// The repository.
		repo:          Repo,
		/// The number.
		number:        u64,
		/// How.
		method:        MergeMethod,
		/// Deletes its branch after.
		delete_branch: bool,
		/// Merges once its requirements are met instead of now.
		auto:          bool,
	},
	/// Turns a pull request's auto-merge off.
	DisableAutoMerge {
		/// The repository.
		repo:   Repo,
		/// The number.
		number: u64,
	},
	/// Closes or reopens an issue or pull request.
	SetOpen {
		/// The repository.
		repo:   Repo,
		/// The number.
		number: u64,
		/// A pull request (else an issue).
		pull:   bool,
		/// Reopen (else close).
		open:   bool,
		/// Why an issue closes.
		reason: Option<CloseReason>,
	},
	/// Marks a pull request ready for review, or converts it to a draft.
	Draft {
		/// The repository.
		repo:   Repo,
		/// The number.
		number: u64,
		/// Convert to a draft (else mark ready).
		draft:  bool,
	},
	/// Changes a pull request's or issue's metadata.
	Edit {
		/// The repository.
		repo:   Repo,
		/// The number.
		number: u64,
		/// A pull request (else an issue).
		pull:   bool,
		/// The change.
		edit:   Edit,
	},
	/// Reruns a run, or only its failed jobs.
	Rerun {
		/// The repository.
		repo:   Repo,
		/// The run.
		run:    u64,
		/// Only the failed jobs (and what they need).
		failed: bool,
	},
	/// Reruns one job (and what it needs).
	RerunJob {
		/// The repository.
		repo: Repo,
		/// The job's run, refreshed after.
		run:  u64,
		/// The job.
		job:  u64,
	},
	/// Cancels a run.
	Cancel {
		/// The repository.
		repo: Repo,
		/// The run.
		run:  u64,
	},
}

impl Act {
	/// Its repository.
	pub const fn repo(&self) -> &Repo {
		match self {
			Self::Comment { repo, .. }
			| Self::Review { repo, .. }
			| Self::Merge { repo, .. }
			| Self::DisableAutoMerge { repo, .. }
			| Self::SetOpen { repo, .. }
			| Self::Draft { repo, .. }
			| Self::Edit { repo, .. }
			| Self::Rerun { repo, .. }
			| Self::RerunJob { repo, .. }
			| Self::Cancel { repo, .. } => repo,
		}
	}

	/// The pull request or issue it changes, by number; `None` for runs.
	pub const fn number(&self) -> Option<u64> {
		match self {
			Self::Comment { number, .. }
			| Self::Review { number, .. }
			| Self::Merge { number, .. }
			| Self::DisableAutoMerge { number, .. }
			| Self::SetOpen { number, .. }
			| Self::Draft { number, .. }
			| Self::Edit { number, .. } => Some(*number),
			Self::Rerun { .. } | Self::RerunJob { .. } | Self::Cancel { .. } => None,
		}
	}

	/// The run it changes; `None` for pull requests and issues.
	pub const fn run(&self) -> Option<u64> {
		match self {
			Self::Rerun { run, .. } | Self::RerunJob { run, .. } | Self::Cancel { run, .. } => {
				Some(*run)
			},
			_ => None,
		}
	}

	/// `gh`'s arguments for it, and what it reads on its standard input.
	fn argv(&self) -> (Vec<String>, Option<Vec<u8>>) {
		let r = |repo: &Repo| repo.to_string();
		let s = |text: &str| text.to_owned();
		match self {
			Self::Comment { repo, number, pull, body } => {
				let noun = if *pull { "pr" } else { "issue" };
				(
					vec![
						s(noun),
						s("comment"),
						number.to_string(),
						s("-R"),
						r(repo),
						s("--body-file"),
						s("-"),
					],
					Some(body.clone().into_bytes()),
				)
			},
			Self::Review { repo, number, verdict, body } => {
				let flag = match verdict {
					Verdict::Approve => "--approve",
					Verdict::RequestChanges => "--request-changes",
					Verdict::Comment => "--comment",
				};
				(
					vec![
						s("pr"),
						s("review"),
						number.to_string(),
						s("-R"),
						r(repo),
						s(flag),
						s("--body-file"),
						s("-"),
					],
					Some(body.clone().into_bytes()),
				)
			},
			Self::Merge { repo, number, method, delete_branch, auto } => {
				let mut argv = vec![s("pr"), s("merge"), number.to_string(), s("-R"), r(repo)];
				argv.push(s(match method {
					MergeMethod::Merge => "--merge",
					MergeMethod::Squash => "--squash",
					MergeMethod::Rebase => "--rebase",
				}));
				if *delete_branch {
					argv.push(s("--delete-branch"));
				}
				if *auto {
					argv.push(s("--auto"));
				}
				(argv, None)
			},
			Self::DisableAutoMerge { repo, number } => (
				vec![s("pr"), s("merge"), number.to_string(), s("-R"), r(repo), s("--disable-auto")],
				None,
			),
			Self::SetOpen { repo, number, pull, open, reason } => {
				let noun = if *pull { "pr" } else { "issue" };
				let verb = if *open { "reopen" } else { "close" };
				let mut argv = vec![s(noun), s(verb), number.to_string(), s("-R"), r(repo)];
				if let (false, false, Some(reason)) = (*pull, *open, reason) {
					argv.push(s("--reason"));
					argv.push(s(match reason {
						CloseReason::Completed => "completed",
						CloseReason::NotPlanned => "not planned",
					}));
				}
				(argv, None)
			},
			Self::Draft { repo, number, draft } => {
				let mut argv = vec![s("pr"), s("ready"), number.to_string(), s("-R"), r(repo)];
				if *draft {
					argv.push(s("--undo"));
				}
				(argv, None)
			},
			Self::Edit { repo, number, pull, edit } => {
				let noun = if *pull { "pr" } else { "issue" };
				let (flag, value) = match edit {
					Edit::Title(title) => ("--title", title),
					Edit::AddLabel(v) => ("--add-label", v),
					Edit::RemoveLabel(v) => ("--remove-label", v),
					Edit::AddAssignee(v) => ("--add-assignee", v),
					Edit::RemoveAssignee(v) => ("--remove-assignee", v),
					Edit::AddReviewer(v) => ("--add-reviewer", v),
					Edit::RemoveReviewer(v) => ("--remove-reviewer", v),
				};
				(
					vec![
						s(noun),
						s("edit"),
						number.to_string(),
						s("-R"),
						r(repo),
						s(flag),
						value.clone(),
					],
					None,
				)
			},
			Self::Rerun { repo, run, failed } => {
				let mut argv = vec![s("run"), s("rerun"), run.to_string(), s("-R"), r(repo)];
				if *failed {
					argv.push(s("--failed"));
				}
				(argv, None)
			},
			Self::RerunJob { repo, job, .. } => {
				(vec![s("run"), s("rerun"), s("-R"), r(repo), s("--job"), job.to_string()], None)
			},
			Self::Cancel { repo, run } => {
				(vec![s("run"), s("cancel"), run.to_string(), s("-R"), r(repo)], None)
			},
		}
	}
}

/// Why GitHub could not answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fail {
	/// `gh` is not installed.
	NoGh,
	/// `gh` is signed out of github.com.
	SignedOut,
	/// This window asks GitHub nothing (a headless session without
	/// fixtures, a phone, a browser tab).
	Unavailable,
	/// `gh` failed: its message.
	Gh(String),
}

impl Fail {
	/// The failure `gh`'s error `why` (its status and standard error) says.
	fn of(why: String) -> Self {
		let lower = why.to_ascii_lowercase();
		if lower.contains("gh auth login")
			|| lower.contains("not logged in")
			|| lower.contains("authentication required")
		{
			Self::SignedOut
		} else {
			Self::Gh(why)
		}
	}
}

/// Where answers come from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Source {
	/// Nowhere: every query fails with [`Fail::Unavailable`].
	#[default]
	Off,
	/// `gh`.
	Gh,
	/// Fixture files under this folder (headless sessions).
	Fixtures(PathBuf),
}

/// The most a JSON answer may hold.
#[cfg(desktop)]
const JSON_LIMIT: usize = 32 << 20;
/// The most a diff or log may hold.
#[cfg(desktop)]
const TEXT_LIMIT: usize = 96 << 20;

impl Source {
	/// Runs `gh args` with `input` on its standard input, or reads fixture
	/// `file` of `repo`: what it printed.
	fn call(
		&self,
		repo: &Repo,
		args: &[&str],
		input: Option<&[u8]>,
		file: &str,
	) -> Result<Vec<u8>, Fail> {
		match self {
			Self::Off => Err(Fail::Unavailable),
			Self::Fixtures(dir) => {
				let path = dir.join(&repo.owner).join(&repo.name).join(file);
				std::fs::read(&path).map_err(|e| Fail::Gh(format!("{}: {e}", path.display())))
			},
			#[cfg(desktop)]
			Self::Gh => {
				let ext = std::path::Path::new(file).extension();
				let text =
					ext.is_some_and(|e| e.eq_ignore_ascii_case("diff") || e.eq_ignore_ascii_case("txt"));
				gh(args, input, if text { TEXT_LIMIT } else { JSON_LIMIT })
			},
			#[cfg(not(desktop))]
			Self::Gh => {
				let _ = (args, input);
				Err(Fail::Unavailable)
			},
		}
	}
}

/// Builds the POSIX `sh` launcher run inside WSL (`--exec /bin/sh -c`) that
/// saves stdin/stdout/stderr to descriptors 3/4/5, resolves the user's login
/// shell (`/etc/passwd`, else `$SHELL`, else `/bin/sh`, following a NixOS-WSL
/// wrapper's sibling `shell` symlink as `stencil_term::shell` does), starts it
/// as an interactive login shell with startup I/O on `/dev/null`, and runs
/// `$body` after restoring the original descriptors.
#[cfg(any(all(desktop, windows), test))]
macro_rules! wsl_gh_script {
	($body:literal) => {
		concat!(
			"exec 3<&0 4>&1 5>&2; ",
			"s=$(getent passwd \"$(id -un)\" 2>/dev/null); s=${s##*:}; ",
			"case $s in /*) ;; *) s=${SHELL:-/bin/sh} ;; esac; ",
			"[ -x \"$s\" ] || s=/bin/sh; ",
			"n=${s##*/}; ",
			"case $n in bash|zsh|fish) ;; *) [ -L \"${s%/*}/shell\" ] && ",
			"t=$(readlink -f \"${s%/*}/shell\") && n=${t##*/} ;; esac; ",
			"r='exec 0<&3 1>&4 2>&5 3<&- 4>&- 5>&-; ",
			"unset TERN_ENV_CAPTURE TERN_WSL_GH_RUN; ",
			$body,
			"'; ",
			"export TERN_ENV_CAPTURE=1; ",
			"case $n in ",
			"bash|zsh|sh|dash|ksh|mksh|ash|yash) ",
			"exec \"$s\" -l -i -c \"$r\" _ \"$@\" </dev/null >/dev/null 2>/dev/null ;; ",
			"fish) ",
			"TERN_WSL_GH_RUN=$r exec \"$s\" -l -i -c ",
			"'exec /bin/sh -c \"$TERN_WSL_GH_RUN\" _ $argv' -- \"$@\" </dev/null >/dev/null \
			 2>/dev/null ;; ",
			"*) ",
			"exec /bin/sh -l -c \"$r\" _ \"$@\" </dev/null >/dev/null 2>/dev/null ;; ",
			"esac",
		)
	};
}

/// Shell snippet run inside WSL by [`wsl_gh_command`].
///
/// Runs the user's interactive login shell with startup I/O on `/dev/null` so
/// startup files (`/etc/profile`, `~/.profile`, `~/.bash_profile`, `~/.bashrc`,
/// `~/.zprofile`, `~/.zshrc`, `config.fish`) populate `PATH` (mise shims,
/// `~/.local/bin`, Homebrew, Nix) without corrupting stdout/stderr or consuming
/// stdin. Restores the original descriptors, checks for `gh` (exiting 127 if
/// absent), sets non-interactive `gh` variables without relying on `WSLENV`,
/// and passes `args` verbatim via `"$@"`. Its first output line is
/// [`WSL_GH_MARK`], which [`wsl_gh_output`] takes off again.
#[cfg(any(all(desktop, windows), test))]
const WSL_GH_SCRIPT: &str = wsl_gh_script!(
	"command -v gh >/dev/null 2>&1 || exit 127; echo tern-gh; export GH_PROMPT_DISABLED=1 \
	 GH_NO_UPDATE_NOTIFIER=1 NO_COLOR=1; exec gh \"$@\""
);

/// The line [`WSL_GH_SCRIPT`] prints right before it runs `gh`.
#[cfg(any(all(desktop, windows), test))]
const WSL_GH_MARK: &[u8] = b"tern-gh\n";

/// Interactive variant of [`WSL_GH_SCRIPT`] for terminal tabs (`gh auth login`,
/// `gh pr checkout`) that prompt the user on a PTY.
#[cfg(any(all(desktop, windows), test))]
const WSL_GH_INTERACTIVE_SCRIPT: &str = wsl_gh_script!("exec gh \"$@\"");

/// Builds a `wsl.exe` command that runs `gh args` inside `distro`'s interactive
/// login shell.
///
/// Uses `--exec /bin/sh -c` instead of `wsl.exe --` so every element of `args`
/// crosses into WSL verbatim without space-concatenation or shell-quoting bugs,
/// and sets `WSL_UTF8=1` so `wsl.exe`'s own diagnostics are UTF-8.
#[cfg(any(all(desktop, windows), test))]
pub(crate) fn wsl_gh_command(distro: &str, cwd: &str, args: &[&str]) -> std::process::Command {
	let mut command = std::process::Command::new("wsl.exe");
	command
		.env("WSL_UTF8", "1")
		.args(["-d", distro, "--cd", cwd, "--exec", "/bin/sh", "-c", WSL_GH_SCRIPT, "_"])
		.args(args);
	command
}

/// Arguments for `wsl.exe` to run `gh args` interactively on a PTY inside
/// `distro`'s login shell (used for `gh auth login` and `gh pr checkout` tabs).
#[cfg(any(all(desktop, windows), test))]
pub(crate) fn wsl_gh_interactive_args(distro: &str, cwd: &str, args: &[&str]) -> Vec<String> {
	["-d", distro, "--cd", cwd, "--exec", "/bin/sh", "-c", WSL_GH_INTERACTIVE_SCRIPT, "_"]
		.into_iter()
		.chain(args.iter().copied())
		.map(str::to_owned)
		.collect()
}

/// Whether `gh` is installed on the native Windows `PATH` that panes start
/// with.
#[cfg(windows)]
pub(crate) fn native_gh_installed() -> bool {
	let pane = stencil_login::env::pane("gh", &[]);
	let path = pane
		.as_deref()
		.and_then(|env| {
			env.iter()
				.find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
		})
		.map_or_else(|| std::env::var_os("PATH").unwrap_or_default(), |(_, path)| path.into());
	stencil_os::path::which("gh", &path, None).is_some()
}

/// Whether `why` from [`stencil_os::bounded::output`] indicates `gh` was not
/// found inside WSL (exit status 127 from [`WSL_GH_SCRIPT`]).
///
/// Matches both Windows (`exit code: 127`) and Unix (`exit status: 127`)
/// [`std::process::ExitStatus`] formats, ahead of any truncated stderr head.
#[cfg(any(all(desktop, windows), test))]
fn wsl_gh_missing(why: &str) -> bool {
	why.strip_prefix("exit code: 127")
		.or_else(|| why.strip_prefix("exit status: 127"))
		.is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
}

/// What `gh` itself wrote in `out`, a [`wsl_gh_command`]'s output; `None`
/// when it never ran. A startup file ending in `exec fish` drops the command
/// and still exits 0, which must not read as a comment or merge that went
/// through.
#[cfg(any(all(desktop, windows), test))]
pub(crate) fn wsl_gh_output(mut out: Vec<u8>) -> Option<Vec<u8>> {
	if !out.starts_with(WSL_GH_MARK) {
		return None;
	}
	out.drain(..WSL_GH_MARK.len());
	Some(out)
}

/// Runs `gh args` (input on its standard input): its output.
///
/// On Windows, falls back to `gh` inside the default WSL distribution when
/// native `gh` is not installed.
#[cfg(desktop)]
fn gh(args: &[&str], input: Option<&[u8]>, limit: usize) -> Result<Vec<u8>, Fail> {
	use std::time::{Duration, Instant};

	use stencil_os::{
		bounded::{self, Bounded},
		console,
	};

	/// How long one call may take.
	const TIMEOUT: Duration = Duration::from_mins(2);

	let _span = tracing::debug_span!("gh", args = %args.join(" ")).entered();
	let deadline = Instant::now() + TIMEOUT;
	let native = stencil_login::env::command("gh", args)
		.ok_or(Bounded::NotFound)
		.and_then(|mut command| {
			console::windowless(&mut command)
				.current_dir(std::env::temp_dir())
				.env("GH_PROMPT_DISABLED", "1")
				.env("GH_NO_UPDATE_NOTIFIER", "1")
				.env("NO_COLOR", "1");
			bounded::output(command, input, deadline, limit)
		});
	match native {
		Ok(out) => Ok(out),
		#[cfg(windows)]
		Err(Bounded::NotFound) => match crate::pathlink::default_distro() {
			Some(distro) => {
				let mut command = wsl_gh_command(distro, "/tmp", args);
				console::windowless(&mut command);
				let out = bounded::output(command, input, deadline, limit).map_err(|e| match e {
					Bounded::NotFound => Fail::NoGh,
					Bounded::Failed(why) if wsl_gh_missing(&why) => Fail::NoGh,
					Bounded::Failed(why) => {
						tracing::debug!(%why, "wsl gh failed");
						Fail::of(why)
					},
				})?;
				wsl_gh_output(out)
					.ok_or_else(|| Fail::Gh("the WSL login shell did not run gh".to_owned()))
			},
			None => Err(Fail::NoGh),
		},
		#[cfg(not(windows))]
		Err(Bounded::NotFound) => Err(Fail::NoGh),
		Err(Bounded::Failed(why)) => {
			tracing::debug!(%why, "gh failed");
			Err(Fail::of(why))
		},
	}
}

/// Reads `bytes` as JSON.
fn json<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, Fail> {
	serde_json::from_slice(bytes).map_err(|e| Fail::Gh(format!("unexpected answer from gh: {e}")))
}

/// Reads `gh api --paginate`'s pages (one JSON array after another) as one
/// list.
fn pages<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<Vec<T>, Fail> {
	let mut out = Vec::new();
	for page in serde_json::Deserializer::from_slice(bytes).into_iter::<Vec<T>>() {
		out.extend(page.map_err(|e| Fail::Gh(format!("unexpected answer from gh: {e}")))?);
	}
	Ok(out)
}

/// Reads issue `number` of `slug` through `call` (`gh`'s arguments and the
/// fixture file). `gh` refuses an issue's projects when the number is a
/// pull request's: then only its address is read, which tells the page to
/// show the pull request ([`Issue::is_pull`]).
fn issue(
	call: impl Fn(&[&str], &str) -> Result<Vec<u8>, Fail>,
	slug: &str,
	number: u64,
) -> Result<Issue, Fail> {
	let n = number.to_string();
	let file = format!("issue-{n}.json");
	let view = |fields| call(&["issue", "view", &n, "-R", slug, "--json", fields], &file);
	let out = match view(ISSUE_FIELDS) {
		// A number that is neither reads "to an issue or pull request".
		Err(Fail::Gh(why)) if why.contains("Could not resolve to an Issue with the number") => {
			view("number,url")
		},
		out => out,
	}?;
	json(&out)
}

/// Asks `source` `query`.
///
/// # Errors
///
/// [`Fail`] when `gh` is missing, signed out or failed (a page that does
/// not exist among those), or its answer did not read.
pub fn fetch(source: &Source, query: &Query) -> Result<Data, Fail> {
	let repo = query.repo();
	let slug = repo.to_string();
	let call = |args: &[&str], file: &str| source.call(repo, args, None, file);
	match query {
		Query::Repo(repo) => {
			let args = graphql(REPO_QUERY, &[("owner", &repo.owner), ("name", &repo.name)]);
			let out = call(&as_strs(&args), "repo.json")?;
			Ok(Data::Repo(json::<RepoAnswer>(&out)?.into_info()))
		},
		Query::Search { pulls, state, query, after, .. } => {
			let (kind, file) = if *pulls {
				("is:pr", "pulls")
			} else {
				("is:issue", "issues")
			};
			let terms = search_terms(query);
			let base = format!("repo:{slug} {kind} {terms}");
			let mut q = base.clone();
			if let Some(qualifier) = state.qualifier() {
				q.push(' ');
				q.push_str(qualifier);
			}
			if !terms.contains("sort:") {
				q.push_str(" sort:created-desc");
			}
			let open = format!("{base} is:open");
			let closed = format!("{base} is:closed");
			let mut vars =
				vec![("q", q.as_str()), ("open", open.as_str()), ("closed", closed.as_str())];
			if let Some(after) = after {
				vars.push(("after", after.as_str()));
			}
			let args = graphql(SEARCH_QUERY, &vars);
			let state = format!("{state:?}").to_ascii_lowercase();
			let out = call(&as_strs(&args), &format!("{file}-{state}.json"))?;
			Ok(Data::Found(json::<SearchAnswer>(&out)?.into_found()))
		},
		Query::Pull(_, number) => {
			let n = number.to_string();
			let out = call(
				&["pr", "view", &n, "-R", &slug, "--json", PULL_FIELDS],
				&format!("pull-{n}.json"),
			)?;
			Ok(Data::Pull(Box::new(json(&out)?)))
		},
		Query::Issue(_, number) => Ok(Data::Issue(Box::new(issue(call, &slug, *number)?))),
		Query::Timeline(_, number) => {
			let path = format!("repos/{slug}/issues/{number}/timeline?per_page=100");
			let out = call(&["api", &path, "--paginate"], &format!("timeline-{number}.json"))?;
			Ok(Data::Timeline(pages(&out)?))
		},
		Query::ReviewComments(_, number) => {
			let path = format!("repos/{slug}/pulls/{number}/comments?per_page=100");
			let out = call(&["api", &path, "--paginate"], &format!("review-comments-{number}.json"))?;
			Ok(Data::ReviewComments(pages(&out)?))
		},
		Query::Diff(_, number) => {
			let n = number.to_string();
			let out =
				call(&["pr", "diff", &n, "-R", &slug, "--color", "never"], &format!("pull-{n}.diff"))?;
			Ok(Data::Diff(diff::parse(&out)))
		},
		Query::File { path, at, .. } => {
			let url = contents_path(&slug, path, at);
			let raw = "Accept: application/vnd.github.raw+json";
			let out = call(&["api", &url, "-H", raw], &format!("contents/{path}"))?;
			Ok(Data::File(String::from_utf8_lossy_owned(out)))
		},
		Query::Runs(_, filter, page) => {
			let path = runs_path(&slug, filter, *page);
			let out = call(&["api", &path], "runs.json")?;
			Ok(Data::Runs(json(&out)?))
		},
		Query::Workflows(_) => {
			let path = format!("repos/{slug}/actions/workflows?per_page=100");
			let out = call(&["api", &path], "workflows.json")?;
			Ok(Data::Workflows(json::<WorkflowsAnswer>(&out)?.workflows))
		},
		Query::Run(_, id) => {
			let out =
				call(&["api", &format!("repos/{slug}/actions/runs/{id}")], &format!("run-{id}.json"))?;
			let run = json(&out)?;
			let jobs_path = format!("repos/{slug}/actions/runs/{id}/jobs?per_page=100");
			let out = call(&["api", &jobs_path, "--paginate"], &format!("run-{id}-jobs.json"))?;
			let jobs: Vec<Job> = paged_field::<JobsAnswer>(&out)?
				.into_iter()
				.flat_map(|page| page.jobs)
				.collect();
			// Artifacts and annotations are extras: the run shows without them.
			let artifacts_path = format!("repos/{slug}/actions/runs/{id}/artifacts?per_page=100");
			let artifacts = call(&["api", &artifacts_path], &format!("run-{id}-artifacts.json"))
				.ok()
				.and_then(|out| json::<ArtifactsAnswer>(&out).ok())
				.map_or_default(|a| a.artifacts);
			let annotations = jobs
				.iter()
				.filter(|job| job.outcome().done() && job.outcome() != super::model::Outcome::Skipped)
				.take(ANNOTATED_JOBS)
				.flat_map(|job| {
					let path = format!("repos/{slug}/check-runs/{}/annotations?per_page=50", job.id);
					call(&["api", &path], &format!("annotations-{}.json", job.id))
						.ok()
						.and_then(|out| json::<Vec<super::model::Annotation>>(&out).ok())
						.unwrap_or_default()
						.into_iter()
						.map(move |a| (job.id, a))
				})
				.collect();
			Ok(Data::Run(Box::new(RunDetail { run, jobs, artifacts, annotations })))
		},
		Query::Log { run, job, .. } => {
			let (run, job) = (run.to_string(), job.to_string());
			let out = call(
				&["run", "view", &run, "-R", &slug, "--log", "--job", &job],
				&format!("log-{job}.txt"),
			)?;
			Ok(Data::Log(JobLog::parse(&String::from_utf8_lossy(&out))))
		},
	}
}

/// The API path of file `path` of `slug` at commit `at`.
fn contents_path(slug: &str, path: &str, at: &str) -> String {
	let mut url = url::Url::parse("https://api.github.com").expect("a constant URL");
	url.path_segments_mut()
		.expect("an https URL has a path")
		.extend(path.split('/'));
	format!("repos/{slug}/contents{}?ref={at}", url.path())
}

/// How many finished jobs of a run have their annotations read (each one
/// request).
const ANNOTATED_JOBS: usize = 12;

/// Runs `act` through `source` (a fixture source changes nothing).
///
/// # Errors
///
/// [`Fail`] when `gh` is missing, signed out or refused (its message says
/// why: no permission, checks failing, a conflict).
pub fn act(source: &Source, act: &Act) -> Result<(), Fail> {
	if let Source::Fixtures(_) = source {
		return Ok(());
	}
	let (argv, input) = act.argv();
	source
		.call(act.repo(), &as_strs(&argv), input.as_deref(), "act.json")
		.map(drop)
}

/// The REST path of runs page `page` matching `filter`.
fn runs_path(slug: &str, filter: &RunFilter, page: u32) -> String {
	let mut path = if filter.workflow.is_empty() {
		format!("repos/{slug}/actions/runs?per_page={PAGE}&page={page}")
	} else {
		format!("repos/{slug}/actions/workflows/{}/runs?per_page={PAGE}&page={page}", filter.workflow)
	};
	for (key, value) in [
		("branch", &filter.branch),
		("status", &filter.status),
		("event", &filter.event),
		("actor", &filter.actor),
	] {
		if !value.is_empty() {
			path.push('&');
			path.push_str(key);
			path.push('=');
			path.extend(url::form_urlencoded::byte_serialize(value.as_bytes()));
		}
	}
	path
}

/// A list's own search terms, without the qualifiers the list sets itself
/// (`repo:`, `is:pr`, `is:issue`, states).
fn search_terms(query: &str) -> String {
	query
		.split_whitespace()
		.filter(|w| {
			!w.starts_with("repo:")
				&& !matches!(
					*w,
					"is:pr"
						| "is:issue"
						| "is:open"
						| "is:closed"
						| "is:merged"
						| "state:open"
						| "state:closed"
				)
		})
		.collect::<Vec<_>>()
		.join(" ")
}

/// `gh api graphql`'s arguments for `query` with string variables `vars`.
fn graphql(query: &str, vars: &[(&str, &str)]) -> Vec<String> {
	let mut args = vec![String::from("api"), String::from("graphql"), String::from("-f")];
	args.push(format!("query={query}"));
	for (key, value) in vars {
		args.push(String::from("-f"));
		args.push(format!("{key}={value}"));
	}
	args
}

/// `args` borrowed.
fn as_strs(args: &[String]) -> Vec<&str> {
	args.iter().map(String::as_str).collect()
}

/// Reads `gh api --paginate`'s pages of an object answer (one object after
/// another).
fn paged_field<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<Vec<T>, Fail> {
	serde_json::Deserializer::from_slice(bytes)
		.into_iter::<T>()
		.map(|page| page.map_err(|e| Fail::Gh(format!("unexpected answer from gh: {e}"))))
		.collect()
}

/// The GraphQL query behind [`Query::Repo`].
const REPO_QUERY: &str = "query($owner: String!, $name: String!) {
  viewer { login }
  repository(owner: $owner, name: $name) {
    viewerPermission mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed
    deleteBranchOnMerge isPrivate description
    defaultBranchRef { name }
    labels(first: 100) { nodes { name color description } }
    assignableUsers(first: 100) { nodes { login name } }
  }
}";

/// The GraphQL query behind [`Query::Search`].
const SEARCH_QUERY: &str = "query($q: String!, $open: String!, $closed: String!, $after: String) {
  open: search(query: $open, type: ISSUE, first: 0) { issueCount }
  closed: search(query: $closed, type: ISSUE, first: 0) { issueCount }
  search(query: $q, type: ISSUE, first: 30, after: $after) {
    issueCount
    pageInfo { hasNextPage endCursor }
    nodes {
      __typename
      ... on PullRequest {
        number title url state isDraft createdAt updatedAt closedAt mergedAt
        author { login avatarUrl }
        labels(first: 20) { nodes { name color description } }
        assignees(first: 10) { nodes { login avatarUrl } }
        comments { totalCount }
        headRefName baseRefName reviewDecision
        milestone { title }
        commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }
      }
      ... on Issue {
        number title url state stateReason createdAt updatedAt closedAt
        author { login avatarUrl }
        labels(first: 20) { nodes { name color description } }
        assignees(first: 10) { nodes { login avatarUrl } }
        comments { totalCount }
        milestone { title }
        closedByPullRequestsReferences(first: 0) { totalCount }
      }
    }
  }
}";

/// A GraphQL list of nodes (`{ "nodes": [...] }`).
#[derive(Deserialize)]
#[serde(bound = "T: Deserialize<'de>")]
struct Nodes<T> {
	#[serde(default)]
	nodes: Vec<T>,
}

impl<T> Default for Nodes<T> {
	fn default() -> Self {
		Self { nodes: Vec::new() }
	}
}

/// [`REPO_QUERY`]'s answer.
#[derive(Deserialize)]
struct RepoAnswer {
	data: RepoData,
}

#[derive(Deserialize)]
struct RepoData {
	viewer:     super::model::Actor,
	repository: RepoFacts,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct RepoFacts {
	viewer_permission:      Option<String>,
	merge_commit_allowed:   bool,
	squash_merge_allowed:   bool,
	rebase_merge_allowed:   bool,
	delete_branch_on_merge: bool,
	is_private:             bool,
	description:            Option<String>,
	default_branch_ref:     Option<BranchName>,
	labels:                 Nodes<super::model::Label>,
	assignable_users:       Nodes<super::model::Actor>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BranchName {
	name: String,
}

impl RepoAnswer {
	fn into_info(self) -> RepoInfo {
		let facts = self.data.repository;
		RepoInfo {
			viewer:                 self.data.viewer.login,
			permission:             facts.viewer_permission.unwrap_or_default(),
			merge_commit:           facts.merge_commit_allowed,
			squash:                 facts.squash_merge_allowed,
			rebase:                 facts.rebase_merge_allowed,
			delete_branch_on_merge: facts.delete_branch_on_merge,
			private:                facts.is_private,
			description:            facts.description.unwrap_or_default(),
			default_branch:         facts.default_branch_ref.map_or_default(|b| b.name),
			labels:                 facts.labels.nodes,
			people:                 facts.assignable_users.nodes,
		}
	}
}

/// [`SEARCH_QUERY`]'s answer.
#[derive(Deserialize)]
struct SearchAnswer {
	data: SearchData,
}

#[derive(Deserialize)]
struct SearchData {
	open:   IssueCount,
	closed: IssueCount,
	search: SearchPage,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct IssueCount {
	issue_count: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchPage {
	issue_count: u32,
	page_info:   PageInfo,
	nodes:       Vec<SearchNode>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct PageInfo {
	has_next_page: bool,
	end_cursor:    Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct SearchNode {
	#[serde(rename = "__typename")]
	kind: String,
	number: u64,
	title: String,
	url: String,
	state: String,
	state_reason: Option<String>,
	is_draft: bool,
	created_at: String,
	updated_at: String,
	closed_at: Option<String>,
	merged_at: Option<String>,
	author: Option<super::model::Actor>,
	labels: Nodes<super::model::Label>,
	assignees: Nodes<super::model::Actor>,
	comments: super::model::Count,
	head_ref_name: Option<String>,
	base_ref_name: Option<String>,
	review_decision: Option<String>,
	milestone: Option<Title>,
	commits: Nodes<CommitNode>,
	closed_by_pull_requests_references: super::model::Count,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Title {
	title: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CommitNode {
	commit: Rollup,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Rollup {
	status_check_rollup: Option<RollupState>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RollupState {
	state: String,
}

impl SearchAnswer {
	fn into_found(self) -> Found {
		let SearchData { open, closed, search } = self.data;
		let items = search
			.nodes
			.into_iter()
			// A search can match other kinds (discussions); lists show neither.
			.filter(|n| n.kind == "PullRequest" || n.kind == "Issue")
			.map(|n| Item {
				pull:       n.kind == "PullRequest",
				number:     n.number,
				title:      n.title,
				url:        n.url,
				state:      n.state,
				reason:     n.state_reason.unwrap_or_default(),
				draft:      n.is_draft,
				author:     n.author,
				created_at: n.created_at,
				updated_at: n.updated_at,
				closed_at:  n.closed_at,
				merged_at:  n.merged_at,
				labels:     n.labels.nodes,
				assignees:  n.assignees.nodes,
				comments:   n.comments.total_count,
				review:     n.review_decision.unwrap_or_default(),
				checks:     n
					.commits
					.nodes
					.into_iter()
					.next()
					.and_then(|c| c.commit.status_check_rollup)
					.map(|r| r.state),
				head:       n.head_ref_name.unwrap_or_default(),
				base:       n.base_ref_name.unwrap_or_default(),
				milestone:  n.milestone.map(|m| m.title),
				linked:     n.closed_by_pull_requests_references.total_count,
			})
			.collect();
		Found {
			items,
			total: search.issue_count,
			open: open.issue_count,
			closed: closed.issue_count,
			next: search
				.page_info
				.has_next_page
				.then_some(search.page_info.end_cursor)
				.flatten(),
		}
	}
}

/// The workflows list's answer.
#[derive(Deserialize, Default)]
#[serde(default)]
struct WorkflowsAnswer {
	workflows: Vec<Workflow>,
}

/// One page of a run's jobs.
#[derive(Deserialize, Default)]
#[serde(default)]
struct JobsAnswer {
	jobs: Vec<Job>,
}

/// A run's artifacts.
#[derive(Deserialize, Default)]
#[serde(default)]
struct ArtifactsAnswer {
	artifacts: Vec<Artifact>,
}

#[cfg(test)]
mod tests {
	use super::*;

	fn tern() -> Repo {
		Repo::new("stencil-hq", "tern")
	}

	#[test]
	fn changes_spell_as_gh_takes_them() {
		let close = Act::SetOpen {
			repo:   tern(),
			number: 86,
			pull:   false,
			open:   false,
			reason: Some(CloseReason::NotPlanned),
		};
		assert_eq!(close.argv().0, [
			"issue",
			"close",
			"86",
			"-R",
			"stencil-hq/tern",
			"--reason",
			"not planned"
		]);
		// Pull requests close without a reason.
		let close_pull = Act::SetOpen {
			repo:   tern(),
			number: 91,
			pull:   true,
			open:   false,
			reason: Some(CloseReason::Completed),
		};
		assert_eq!(close_pull.argv().0, ["pr", "close", "91", "-R", "stencil-hq/tern"]);
		let merge = Act::Merge {
			repo:          tern(),
			number:        91,
			method:        MergeMethod::Squash,
			delete_branch: true,
			auto:          true,
		};
		assert_eq!(merge.argv().0, [
			"pr",
			"merge",
			"91",
			"-R",
			"stencil-hq/tern",
			"--squash",
			"--delete-branch",
			"--auto"
		]);
		let review = Act::Review {
			repo:    tern(),
			number:  91,
			verdict: Verdict::RequestChanges,
			body:    String::from("Please split this."),
		};
		let (argv, input) = review.argv();
		assert_eq!(argv[5], "--request-changes");
		assert_eq!(input.as_deref(), Some(&b"Please split this."[..]));
	}

	#[test]
	fn run_pages_carry_their_filter() {
		let filter = RunFilter {
			workflow: String::from("ci.yml"),
			branch: String::from("fix/a b"),
			status: String::from("failure"),
			..RunFilter::default()
		};
		assert_eq!(
			runs_path("o/r", &filter, 2),
			"repos/o/r/actions/workflows/ci.yml/runs?per_page=30&page=2&branch=fix%2Fa+b&\
			 status=failure"
		);
		assert_eq!(
			runs_path("o/r", &RunFilter::default(), 1),
			"repos/o/r/actions/runs?per_page=30&page=1"
		);
	}

	#[test]
	fn file_paths_are_escaped_whole() {
		assert_eq!(
			contents_path("o/r", "docs/a b#1?.md", "abc"),
			"repos/o/r/contents/docs/a%20b%231%3F.md?ref=abc"
		);
	}

	#[test]
	fn list_searches_drop_the_qualifiers_the_list_sets() {
		assert_eq!(search_terms("repo:x/y is:pr is:open label:ui  crash"), "label:ui crash");
	}

	#[test]
	fn fixtures_answer_by_file_and_changes_do_nothing() {
		let dir = tempfile::tempdir().expect("temp dir");
		let repo_dir = dir.path().join("stencil-hq").join("tern");
		std::fs::create_dir_all(&repo_dir).expect("fixture dir");
		std::fs::write(repo_dir.join("pull-7.diff"), "diff --git a/x b/x\n").expect("fixture");
		let source = Source::Fixtures(dir.path().to_owned());
		let Ok(Data::Diff(files)) = fetch(&source, &Query::Diff(tern(), 7)) else {
			panic!("the diff reads");
		};
		assert_eq!(files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["x"]);
		assert!(matches!(fetch(&source, &Query::Pull(tern(), 7)), Err(Fail::Gh(_))));
		assert_eq!(fetch(&Source::Off, &Query::Pull(tern(), 7)), Err(Fail::Unavailable));
		let cancel = Act::Cancel { repo: tern(), run: 1 };
		assert_eq!(act(&source, &cancel), Ok(()));
	}

	#[test]
	fn searches_read_into_pages_with_counts_and_a_cursor() {
		let answer = r#"{"data":{"open":{"issueCount":40},"closed":{"issueCount":32},
			"search":{"issueCount":40,"pageInfo":{"hasNextPage":true,"endCursor":"Y3Vy"},
			"nodes":[{"__typename":"PullRequest","number":91,"title":"feat: icons","url":"u",
			"state":"OPEN","isDraft":true,"author":{"login":"ada","avatarUrl":"a"},
			"labels":{"nodes":[{"name":"ui","color":"bfd4f2"}]},"assignees":{"nodes":[]},
			"comments":{"totalCount":3},"headRefName":"icons","baseRefName":"main",
			"reviewDecision":null,"milestone":null,
			"commits":{"nodes":[{"commit":{"statusCheckRollup":{"state":"FAILURE"}}}]}},
			{"__typename":"Discussion"}]}}}"#;
		let found = json::<SearchAnswer>(answer.as_bytes())
			.expect("reads")
			.into_found();
		assert_eq!((found.total, found.open, found.closed), (40, 40, 32));
		assert_eq!(found.next.as_deref(), Some("Y3Vy"));
		assert_eq!(found.items.len(), 1);
		let item = &found.items[0];
		assert_eq!(item.pull_status(), super::super::model::PullStatus::Draft);
		assert_eq!(item.checks.as_deref(), Some("FAILURE"));
		assert_eq!(item.comments, 3);
	}

	#[test]
	fn paginated_answers_join_their_pages() {
		let two = br#"[{"event":"labeled"}][{"event":"closed"},{"event":"reopened"}]"#;
		let events: Vec<Event> = pages(two).expect("reads");
		let kinds: Vec<&str> = events.iter().map(|e| e.event.as_str()).collect();
		assert_eq!(kinds, ["labeled", "closed", "reopened"]);
	}

	#[test]
	fn an_issue_number_that_is_a_pull_requests_reads_its_address() {
		let gh = |args: &[&str], _: &str| {
			if args
				.last()
				.is_some_and(|fields| fields.contains("projectItems"))
			{
				return Err(Fail::Gh(String::from(
					"exit status: 1: \"GraphQL: Could not resolve to an Issue with the number of 401. \
					 (repository.issue)\"",
				)));
			}
			Ok(br#"{"number":401,"url":"https://github.com/o/r/pull/401"}"#.to_vec())
		};
		assert!(issue(gh, "o/r", 401).expect("reads").is_pull());

		let calls = std::cell::Cell::new(0);
		let missing = Fail::Gh(String::from(
			"GraphQL: Could not resolve to an issue or pull request with the number of 9.",
		));
		let gh = |_: &[&str], _: &str| {
			calls.set(calls.get() + 1);
			Err(missing.clone())
		};
		assert_eq!(issue(gh, "o/r", 9), Err(missing.clone()));
		assert_eq!(calls.get(), 1, "asked once");
	}

	#[test]
	fn wsl_gh_command_preserves_args_isolates_startup_and_flags_missing_gh() {
		let command = wsl_gh_command("Ubuntu", "/tmp", &["api", "graphql", "-f", "q=a 'b' \"c\""]);
		assert_eq!(command.get_program(), "wsl.exe");
		assert!(
			command
				.get_envs()
				.any(|(k, v)| k == "WSL_UTF8" && v == Some(std::ffi::OsStr::new("1"))),
			"WSL_UTF8=1 must be set on wsl.exe"
		);
		let args: Vec<&str> = command
			.get_args()
			.map(|a| a.to_str().expect("utf8"))
			.collect();
		assert_eq!(args, [
			"-d",
			"Ubuntu",
			"--cd",
			"/tmp",
			"--exec",
			"/bin/sh",
			"-c",
			WSL_GH_SCRIPT,
			"_",
			"api",
			"graphql",
			"-f",
			"q=a 'b' \"c\"",
		]);

		assert_eq!(
			wsl_gh_interactive_args("Ubuntu", "/tmp", &[
				"auth",
				"login",
				"--hostname",
				"github.com",
				"--web",
			]),
			[
				"-d",
				"Ubuntu",
				"--cd",
				"/tmp",
				"--exec",
				"/bin/sh",
				"-c",
				WSL_GH_INTERACTIVE_SCRIPT,
				"_",
				"auth",
				"login",
				"--hostname",
				"github.com",
				"--web",
			]
		);

		assert!(wsl_gh_missing("exit code: 127"));
		assert!(wsl_gh_missing("exit code: 127: \"truncated...\""));
		assert!(wsl_gh_missing("exit status: 127"));
		assert!(wsl_gh_missing("exit status: 127: \"truncated...\""));
		assert!(!wsl_gh_missing("exit code: 1270"));
		assert!(!wsl_gh_missing("exit status: 1270"));
		assert!(!wsl_gh_missing("exit code: 1: \"exit code: 127\""));
		assert!(!wsl_gh_missing("exit status: 1"));
		assert!(!wsl_gh_missing(""));
		assert_eq!(wsl_gh_output(Vec::new()), None, "a shell that exits 0 without running gh");

		#[cfg(unix)]
		{
			use std::{
				os::unix::fs::PermissionsExt as _,
				path::Path,
				time::{Duration, Instant},
			};

			use stencil_os::bounded::{self, Bounded};

			let dir = tempfile::tempdir().expect("temp dir");
			let bin = dir.path().join("bin");
			std::fs::create_dir_all(&bin).expect("bin dir");
			let stub = bin.join("gh");
			std::fs::write(
				&stub,
				"#!/bin/sh\nprintf '%s|%s|%s|%s|%s|%s\n' \"${GH_PROMPT_DISABLED:-}\" \
				 \"${GH_NO_UPDATE_NOTIFIER:-}\" \"${NO_COLOR:-}\" \"${TERN_ENV_CAPTURE:-}\" \"$#\" \
				 \"$2\"\ncat\n",
			)
			.expect("write stub");
			std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");

			let run = |label: &str, shell: &str, home: &Path, script: &str, args: &[&str]| {
				let getent_dir = dir.path().join(format!("getent-{label}"));
				std::fs::create_dir_all(&getent_dir).expect("getent dir");
				let getent = getent_dir.join("getent");
				std::fs::write(
					&getent,
					format!("#!/bin/sh\necho me:x:1:1::{}:{shell}\n", home.display()),
				)
				.expect("write getent");
				std::fs::set_permissions(&getent, std::fs::Permissions::from_mode(0o755))
					.expect("chmod getent");

				let mut cmd = std::process::Command::new("/bin/sh");
				cmd.env_clear()
					.env("HOME", home)
					.env("PATH", format!("{}:/usr/bin:/bin", getent_dir.display()))
					.args(["-c", script, "_"])
					.args(args);
				bounded::output(cmd, Some(b"body\n"), Instant::now() + Duration::from_secs(10), 4096)
			};

			// Apple's bash, its `/bin/sh` too, closes the descriptors the
			// script saves when it starts as an interactive login shell; the
			// ones WSL distributions ship keep them.
			let apple = cfg!(target_os = "macos");
			let sh = if apple { "/bin/dash" } else { "/bin/sh" };

			// POSIX `sh`: `.profile` runs after `/etc/profile`, prints
			// stdout/stderr noise, and attempts to read stdin; none of it leaks
			// into `gh`'s pipes.
			let sh_home = dir.path().join("home-sh");
			std::fs::create_dir_all(&sh_home).expect("sh home");
			std::fs::write(
				sh_home.join(".profile"),
				format!(
					"echo 'welcome from profile'\necho 'profile stderr' >&2\nread -r eaten || \
					 true\nexport PATH=\"{}:$PATH\"\n",
					bin.display()
				),
			)
			.expect("write sh .profile");
			let out = run("sh", sh, &sh_home, WSL_GH_SCRIPT, &["api", "a 'b' \"c\" $HOME"])
				.expect("sh stub gh succeeds");
			let out = wsl_gh_output(out).expect("gh ran");
			assert_eq!(String::from_utf8_lossy(&out), "1|1|1||2|a 'b' \"c\" $HOME\nbody\n");

			// Interactive variant leaves prompt/color env vars unset.
			let out =
				run("sh-interactive", sh, &sh_home, WSL_GH_INTERACTIVE_SCRIPT, &["auth", "login"])
					.expect("interactive stub gh succeeds");
			assert_eq!(String::from_utf8_lossy(&out), "||||2|login\nbody\n");

			// `bash` with Debian-style `.profile` -> `.bashrc` guarded on `$-`
			// containing `i`: `PATH` added only in `.bashrc` is found and
			// startup output/stdin reads are isolated.
			if !apple && Path::new("/bin/bash").is_file() {
				let bash_home = dir.path().join("home-bash");
				std::fs::create_dir_all(&bash_home).expect("bash home");
				std::fs::write(
					bash_home.join(".profile"),
					"if [ -n \"$BASH_VERSION\" ] && [ -f \"$HOME/.bashrc\" ]; then . \
					 \"$HOME/.bashrc\"; fi\n",
				)
				.expect("write bash .profile");
				std::fs::write(
					bash_home.join(".bashrc"),
					format!(
						"case $- in *i*) ;; *) return;; esac\necho 'welcome from bashrc'\necho 'bashrc \
						 stderr' >&2\nread -r eaten || true\nexport PATH=\"{}:$PATH\"\n",
						bin.display()
					),
				)
				.expect("write .bashrc");
				let out =
					run("bash", "/bin/bash", &bash_home, WSL_GH_SCRIPT, &["api", "a 'b' \"c\" $HOME"])
						.expect("bash stub gh succeeds");
				let out = wsl_gh_output(out).expect("gh ran");
				assert_eq!(String::from_utf8_lossy(&out), "1|1|1||2|a 'b' \"c\" $HOME\nbody\n");
			}

			// `fish` with interactive `config.fish` adding `PATH` and writing
			// noise to stdout/stderr.
			let fish = ["/usr/bin/fish", "/usr/local/bin/fish", "/opt/homebrew/bin/fish"]
				.into_iter()
				.find(|path| Path::new(path).is_file());
			if let Some(fish) = fish {
				let fish_home = dir.path().join("home-fish");
				let fish_cfg = fish_home.join(".config/fish");
				std::fs::create_dir_all(&fish_cfg).expect("fish cfg");
				std::fs::write(
					fish_cfg.join("config.fish"),
					format!(
						"if status is-interactive\n\techo 'welcome from fish'\n\techo 'fish stderr' \
						 >&2\n\tset -gx PATH \"{}\" $PATH\nend\n",
						bin.display()
					),
				)
				.expect("write config.fish");
				let out = run("fish", fish, &fish_home, WSL_GH_SCRIPT, &["api", "a 'b' \"c\" $HOME"])
					.expect("fish stub gh succeeds");
				let out = wsl_gh_output(out).expect("gh ran");
				assert_eq!(String::from_utf8_lossy(&out), "1|1|1||2|a 'b' \"c\" $HOME\nbody\n");
			}

			// Without `gh` on `PATH` (reset by `.profile` after `/etc/profile`,
			// even if the host has a real `gh` or startup writes >200 chars of
			// stderr), exit status 127 maps back to `Fail::NoGh`.
			let empty_bin = dir.path().join("empty");
			std::fs::create_dir_all(&empty_bin).expect("empty dir");
			let missing_home = dir.path().join("home-missing");
			std::fs::create_dir_all(&missing_home).expect("missing home");
			let noise = "x".repeat(300);
			std::fs::write(
				missing_home.join(".profile"),
				format!("echo '{noise}' >&2\nexport PATH=\"{}\"\n", empty_bin.display()),
			)
			.expect("write missing .profile");
			let err = run("missing", sh, &missing_home, WSL_GH_SCRIPT, &["--version"]).unwrap_err();
			match err {
				Bounded::Failed(why) => assert!(wsl_gh_missing(&why), "{why}"),
				other => panic!("expected Failed with exit 127, got {other:?}"),
			}
		}
	}
}

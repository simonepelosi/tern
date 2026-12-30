//! GitHub Actions for a workflow file's view: its runs and the tags of the
//! actions it uses.
//!
//! Runs and the latest run's jobs come from the REST API, answers cached
//! under the host's cache folder; tags from `git ls-remote` (no token and no
//! API rate limit).
//!
//! Both block on the network: call them off the UI thread. Only desktop
//! builds reach the network or start git; elsewhere [`runs`] answers from
//! the cache and [`tags`] is [`NetError::Offline`].

use std::{fs, io, time::Duration};

use serde::Deserialize;
use stencil_data::{
	net::{Fetch, NetError},
	workflow::{JobRun, Run, Runs, Status, StepRun, Tags},
};

use crate::GitError;

/// Why runs or tags could not be had.
#[derive(Debug, thiserror::Error)]
pub enum ActionsError {
	/// Neither the cache nor the network answered.
	#[error(transparent)]
	Net(#[from] NetError),
	/// The API answered something unexpected.
	#[error("unexpected GitHub answer: {0}")]
	Json(#[from] serde_json::Error),
	/// `git ls-remote` failed.
	#[error(transparent)]
	Git(#[from] GitError),
	/// Not an `owner/repo` name.
	#[error("not a GitHub repository: {0}")]
	Repo(String),
}

/// How many runs the strip shows.
const RUNS: usize = 10;
/// How many failed jobs get a log excerpt (each costs a request).
const LOGS: usize = 4;
/// How many log lines an excerpt keeps.
const LOG_LINES: usize = 20;
/// How long a cached log excerpt stands: a finished job's log never changes.
const LOG_AGE: Duration = Duration::from_hours(7 * 24);

/// The last [`RUNS`] runs of `workflow` (its file name, `ci.yml`) in
/// `owner/repo`, the latest run's jobs with their steps and, with a `token`,
/// the failed jobs' log excerpts (the last lines before the failure).
///
/// # Errors
///
/// [`ActionsError`] when the runs or the latest run's jobs could not be
/// fetched or read; a log that cannot be had only leaves its excerpt out.
pub fn runs(
	owner: &str,
	repo: &str,
	workflow: &str,
	token: Option<&str>,
	fetch: Fetch<'_>,
) -> Result<Runs, ActionsError> {
	let _span = tracing::debug_span!("actions_runs").entered();
	let base = format!("https://api.github.com/repos/{owner}/{repo}/actions");
	let now = stencil_time::clock::now();
	let url = format!("{base}/workflows/{}/runs?per_page={RUNS}", percent_encode(workflow));
	let runs = parse_runs(&api_get(&url, token, fetch, |bytes| bytes)?, now)?;
	let mut jobs = Vec::new();
	if let Some(latest) = runs.first() {
		let url = format!("{base}/runs/{}/jobs?per_page=100", latest.id);
		let found = parse_jobs(&api_get(&url, token, fetch, |bytes| bytes)?, now)?;
		jobs.reserve(found.len());
		let mut logs = 0;
		for (id, mut job) in found {
			if let Some(token) = token
				&& job.status == Status::Failure
				&& logs < LOGS
			{
				logs += 1;
				let url = format!("{base}/jobs/{id}/logs");
				let fetch = Fetch { max_age: LOG_AGE, ..fetch };
				let keep = |bytes: Vec<u8>| {
					log_excerpt(&String::from_utf8_lossy(&bytes))
						.unwrap_or_default()
						.into_bytes()
				};
				match api_get(&url, Some(token), fetch, keep) {
					Ok(excerpt) if !excerpt.is_empty() => {
						job.log = Some(String::from_utf8_lossy(&excerpt).into_owned());
					},
					Ok(_) => {},
					Err(error) => tracing::debug!(%error, "no log for a failed job"),
				}
			}
			jobs.push(job);
		}
	}
	Ok(Runs { repo: Some(format!("{owner}/{repo}")), runs, jobs, signed_in: token.is_some() })
}

/// The tags of `repo` (`owner/repo` on github.com) with the commits they
/// name (annotated tags peeled), newest version first: `git ls-remote
/// --tags`.
///
/// # Errors
///
/// [`ActionsError::Repo`] for a malformed name, [`ActionsError::Git`] when
/// git fails (an unknown repository, no network), [`NetError::Offline`] off
/// desktop.
pub fn tags(repo: &str) -> Result<Tags, ActionsError> {
	let valid = repo.split_once('/').is_some_and(|(owner, name)| {
		let part = |part: &str| {
			!part.is_empty()
				&& !part.starts_with(['-', '.'])
				&& part
					.bytes()
					.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
		};
		part(owner) && part(name)
	});
	if !valid {
		return Err(ActionsError::Repo(repo.to_owned()));
	}
	#[cfg(desktop)]
	{
		let url = format!("https://github.com/{repo}");
		// No credential helper: an unknown repository fails rather than
		// asking for a password; a stalled connection gives up.
		let args = [
			"-c",
			"credential.helper=",
			"-c",
			"http.lowSpeedLimit=1",
			"-c",
			"http.lowSpeedTime=20",
			"ls-remote",
			"--tags",
			url.as_str(),
		];
		let config = crate::GitConfig::default();
		let mut command = crate::base_command(&config)?;
		command.args(args);
		let out = crate::run(command, &config.program, &args, None)?;
		Ok(Tags { repo: repo.to_owned(), tags: parse_tags(&String::from_utf8_lossy(&out)) })
	}
	#[cfg(not(desktop))]
	{
		Err(NetError::Offline.into())
	}
}

/// A page of `GET …/workflows/{file}/runs`.
#[derive(Deserialize)]
struct RunsPage {
	/// The runs, newest first.
	workflow_runs: Vec<ApiRun>,
}

/// A run as the API answers it.
#[derive(Deserialize)]
struct ApiRun {
	/// Its id.
	id:             u64,
	/// Its number.
	run_number:     u64,
	/// `queued`, `in_progress`, `completed`, …
	status:         Option<String>,
	/// `success`, `failure`, … once completed.
	conclusion:     Option<String>,
	/// The branch.
	head_branch:    Option<String>,
	/// The event.
	event:          String,
	/// When it (last) started.
	run_started_at: Option<String>,
	/// When it was created.
	created_at:     Option<String>,
	/// When it last changed (its end, once completed).
	updated_at:     Option<String>,
	/// Its page.
	html_url:       String,
}

/// A page of `GET …/runs/{id}/jobs`.
#[derive(Deserialize)]
struct JobsPage {
	/// The jobs.
	jobs: Vec<ApiJob>,
}

/// A job as the API answers it.
#[derive(Deserialize)]
struct ApiJob {
	/// Its id.
	id:           u64,
	/// Its name (`build (macos-14)`).
	name:         String,
	/// Its state.
	status:       Option<String>,
	/// Its outcome.
	conclusion:   Option<String>,
	/// When it started.
	started_at:   Option<String>,
	/// When it ended.
	completed_at: Option<String>,
	/// Its page.
	html_url:     Option<String>,
	/// Its steps.
	#[serde(default)]
	steps:        Vec<ApiStep>,
}

/// A step as the API answers it.
#[derive(Deserialize)]
struct ApiStep {
	/// Its name.
	name:         String,
	/// Its 1-based number.
	number:       u32,
	/// Its state.
	status:       Option<String>,
	/// Its outcome.
	conclusion:   Option<String>,
	/// When it started.
	started_at:   Option<String>,
	/// When it ended.
	completed_at: Option<String>,
}

/// The runs of a `…/runs` page; running ones' durations count to `now`.
fn parse_runs(json: &[u8], now: jiff::Timestamp) -> Result<Vec<Run>, serde_json::Error> {
	let page: RunsPage = serde_json::from_slice(json)?;
	Ok(page
		.workflow_runs
		.into_iter()
		.take(RUNS)
		.map(|run| {
			let status = state(run.status.as_deref(), run.conclusion.as_deref());
			let started = timestamp(run.run_started_at.as_deref())
				.or_else(|| timestamp(run.created_at.as_deref()));
			Run {
				id: run.id,
				number: run.run_number,
				status,
				branch: run.head_branch.unwrap_or_default(),
				event: run.event,
				started,
				seconds: duration(status, started, timestamp(run.updated_at.as_deref()), now),
				url: run.html_url,
			}
		})
		.collect())
}

/// The jobs of a `…/jobs` page with their ids; running ones' durations count
/// to `now`.
fn parse_jobs(json: &[u8], now: jiff::Timestamp) -> Result<Vec<(u64, JobRun)>, serde_json::Error> {
	let page: JobsPage = serde_json::from_slice(json)?;
	Ok(page
		.jobs
		.into_iter()
		.map(|job| {
			let status = state(job.status.as_deref(), job.conclusion.as_deref());
			let steps = job
				.steps
				.into_iter()
				.map(|step| {
					let status = state(step.status.as_deref(), step.conclusion.as_deref());
					StepRun {
						number: step.number,
						name: step.name,
						status,
						seconds: duration(
							status,
							timestamp(step.started_at.as_deref()),
							timestamp(step.completed_at.as_deref()),
							now,
						),
					}
				})
				.collect();
			let run = JobRun {
				name: job.name,
				job: None,
				status,
				seconds: duration(
					status,
					timestamp(job.started_at.as_deref()),
					timestamp(job.completed_at.as_deref()),
					now,
				),
				steps,
				log: None,
				url: job.html_url.unwrap_or_default(),
			};
			(job.id, run)
		})
		.collect())
}

/// The [`Status`] of an API `status` and `conclusion`.
fn state(status: Option<&str>, conclusion: Option<&str>) -> Status {
	match status {
		Some("in_progress") => Status::Running,
		Some("completed") => match conclusion {
			Some("success" | "neutral") => Status::Success,
			Some("cancelled") => Status::Cancelled,
			Some("skipped" | "stale") => Status::Skipped,
			// Waiting for someone to approve it.
			Some("action_required") => Status::Queued,
			// `failure`, `timed_out`, `startup_failure` and any new outcome.
			_ => Status::Failure,
		},
		// `queued`, `waiting`, `requested`, `pending`.
		_ => Status::Queued,
	}
}

/// An API timestamp.
fn timestamp(text: Option<&str>) -> Option<jiff::Timestamp> {
	text?.parse().ok()
}

/// Whole seconds from `start` to `end`, or to `now` while running; `None`
/// before it starts.
fn duration(
	status: Status,
	start: Option<jiff::Timestamp>,
	end: Option<jiff::Timestamp>,
	now: jiff::Timestamp,
) -> Option<u64> {
	let end = match status {
		Status::Queued => return None,
		Status::Running => now,
		_ => end?,
	};
	u64::try_from(end.as_second() - start?.as_second()).ok()
}

/// The last [`LOG_LINES`] lines of a job log up to its failure (the step's
/// `Process completed with exit code` error, else its first error, else the
/// end), with timestamps, colors and group markers removed; `None` when
/// nothing is left.
fn log_excerpt(log: &str) -> Option<String> {
	let lines: Vec<String> = log
		.lines()
		.filter_map(|line| {
			let line = strip_ansi(strip_timestamp(line.trim_start_matches('\u{feff}')));
			if line.starts_with("##[endgroup]") || line.starts_with("##[debug]") {
				return None;
			}
			Some(if let Some(rest) = line.strip_prefix("##[group]") {
				rest.to_owned()
			} else if let Some(rest) = line.strip_prefix("##[error]") {
				format!("Error: {rest}")
			} else if let Some(rest) = line.strip_prefix("##[warning]") {
				format!("Warning: {rest}")
			} else {
				line
			})
		})
		.collect();
	let end = lines
		.iter()
		.position(|line| line.starts_with("Error: Process completed with exit code"))
		.or_else(|| lines.iter().position(|line| line.starts_with("Error: ")))
		.map_or(lines.len(), |i| i + 1);
	let mut window = &lines[end.saturating_sub(LOG_LINES)..end];
	while let [first, rest @ ..] = window
		&& first.trim().is_empty()
	{
		window = rest;
	}
	while let [rest @ .., last] = window
		&& last.trim().is_empty()
	{
		window = rest;
	}
	(!window.is_empty()).then(|| window.join("\n"))
}

/// `line` without the `2024-01-15T10:30:00.1234567Z ` a job log starts each
/// line with.
fn strip_timestamp(line: &str) -> &str {
	let bytes = line.as_bytes();
	let looks = bytes.len() > 20
		&& bytes[..4].iter().all(u8::is_ascii_digit)
		&& bytes[4] == b'-'
		&& bytes[10] == b'T';
	if !looks {
		return line;
	}
	match line.split_once(' ') {
		Some((stamp, rest)) if stamp.ends_with('Z') => rest,
		_ => line,
	}
}

/// `line` without ANSI escape sequences (colors, cursor moves).
fn strip_ansi(line: &str) -> String {
	let mut out = String::with_capacity(line.len());
	let mut chars = line.chars();
	while let Some(c) = chars.next() {
		if c != '\u{1b}' {
			out.push(c);
			continue;
		}
		// CSI: `ESC [` parameters, then a final byte in `@`..=`~`.
		if chars.next() == Some('[') {
			for c in chars.by_ref() {
				if ('@'..='~').contains(&c) {
					break;
				}
			}
		}
	}
	out
}

/// The tags in `git ls-remote --tags` output with their commits (an
/// annotated tag's peeled `^{}` commit over the tag object), newest version
/// first, then the tags that are no version by name.
fn parse_tags(out: &str) -> Vec<(String, String)> {
	let mut tags: Vec<(String, String)> = Vec::new();
	let mut peeled = stencil_hash::HashSet::default();
	for line in out.lines() {
		let Some((sha, name)) = line.split_once('\t') else {
			continue;
		};
		let Some(name) = name.trim().strip_prefix("refs/tags/") else {
			continue;
		};
		let (name, is_peeled) = match name.strip_suffix("^{}") {
			Some(name) => (name, true),
			None => (name, false),
		};
		let sha = sha.trim();
		match tags.iter_mut().find(|(tag, _)| tag == name) {
			Some(entry) => {
				if is_peeled || !peeled.contains(name) {
					sha.clone_into(&mut entry.1);
				}
			},
			None => tags.push((name.to_owned(), sha.to_owned())),
		}
		if is_peeled {
			peeled.insert(name.to_owned());
		}
	}
	tags.sort_by(|(a, _), (b, _)| {
		match (version(a), version(b)) {
			(Some(a), Some(b)) => b.cmp(&a),
			(Some(_), None) => std::cmp::Ordering::Less,
			(None, Some(_)) => std::cmp::Ordering::Greater,
			(None, None) => a.cmp(b),
		}
		.then_with(|| a.cmp(b))
	});
	tags
}

/// How a version tag sorts: its numbers (`v4.2.2` → 4, 2, 2), whether it is
/// a release (no `-beta`) and its pre-release; `None` for other tags.
fn version(tag: &str) -> Option<(Vec<u64>, bool, &str)> {
	let rest = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
	let rest = rest.split_once('+').map_or(rest, |(rest, _)| rest);
	let (core, pre) = rest.split_once('-').unwrap_or((rest, ""));
	let numbers = core
		.split('.')
		.map(|part| part.parse().ok())
		.collect::<Option<Vec<u64>>>()?;
	Some((numbers, pre.is_empty(), pre))
}

/// Percent-encodes a URL path segment.
fn percent_encode(value: &str) -> String {
	use std::fmt::Write as _;
	let mut encoded = String::with_capacity(value.len());
	for byte in value.bytes() {
		if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
			encoded.push(char::from(byte));
		} else {
			let _ = write!(encoded, "%{byte:02X}");
		}
	}
	encoded
}

/// `GET url` from the GitHub API through the cache (`<cache>/github`), with
/// `token` when there is one; `keep` turns a download into what is cached
/// and answered. Offline or off desktop, any cached copy answers.
fn api_get(
	url: &str,
	token: Option<&str>,
	fetch: Fetch<'_>,
	keep: impl FnOnce(Vec<u8>) -> Vec<u8>,
) -> Result<Vec<u8>, NetError> {
	let cached = fetch
		.cache
		.join("github")
		.join(format!("{:016x}", stencil_hash::stable_hash(url.as_bytes())));
	#[cfg(desktop)]
	if fetch.online {
		if is_fresh(&cached, fetch.max_age) {
			match fs::read(&cached) {
				Ok(bytes) => return Ok(bytes),
				Err(error) => tracing::debug!(%error, "cached GitHub answer unreadable"),
			}
		}
		return match download(url, token) {
			Ok(bytes) => {
				let bytes = keep(bytes);
				if let Err(error) = store(&cached, &bytes) {
					tracing::warn!(%error, "could not cache a GitHub answer");
				}
				Ok(bytes)
			},
			// A stale copy beats none.
			Err(error) => fs::read(&cached).map_err(|_| error),
		};
	}
	let _ = (token, keep);
	match fs::read(&cached) {
		Ok(bytes) => Ok(bytes),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Err(NetError::Offline),
		Err(error) => Err(error.into()),
	}
}

/// Whether the cached copy at `path` is younger than `max_age`.
#[cfg(desktop)]
fn is_fresh(path: &std::path::Path, max_age: Duration) -> bool {
	fs::metadata(path)
		.and_then(|m| m.modified())
		.ok()
		.and_then(|modified| modified.elapsed().ok())
		.is_some_and(|age| age < max_age)
}

/// Writes `bytes` to `path` whole or not at all: a temporary file renamed
/// over it.
#[cfg(desktop)]
fn store(path: &std::path::Path, bytes: &[u8]) -> io::Result<()> {
	use std::sync::atomic::{AtomicU64, Ordering};
	static NEXT: AtomicU64 = AtomicU64::new(0);
	if let Some(dir) = path.parent() {
		fs::create_dir_all(dir)?;
	}
	let n = NEXT.fetch_add(1, Ordering::Relaxed);
	let temp = path.with_extension(format!("{}.{n}.tmp", std::process::id()));
	fs::write(&temp, bytes)?;
	fs::rename(&temp, path).inspect_err(|_| {
		let _ = fs::remove_file(&temp);
	})
}

/// `GET url` from the GitHub API, authenticated with `token` when there is
/// one (a redirect to log storage drops it).
#[cfg(desktop)]
fn download(url: &str, token: Option<&str>) -> Result<Vec<u8>, NetError> {
	use std::sync::LazyLock;

	/// The most an answer (a whole job log) may weigh.
	const MAX_BODY: u64 = 32 << 20;
	/// The shared agent: connections are reused between calls.
	static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
		let config = stencil_thread::ureq::config()
			.timeout_global(Some(Duration::from_secs(20)))
			.timeout_connect(Some(Duration::from_secs(10)))
			.http_status_as_error(false)
			.user_agent(concat!("Tern/", env!("CARGO_PKG_VERSION")))
			.build();
		stencil_thread::ureq::agent(config)
	});
	let mut request = AGENT
		.get(url)
		.header("Accept", stencil_filetype::mime::APPLICATION_VND_GITHUB_JSON)
		.header("X-GitHub-Api-Version", "2022-11-28");
	if let Some(token) = token {
		request = request.header("Authorization", format!("Bearer {token}"));
	}
	let mut response = request
		.call()
		.map_err(|e| NetError::Transport(e.to_string()))?;
	let status = response.status().as_u16();
	if !(200..300).contains(&status) {
		tracing::debug!(status, "GitHub refused a request");
		return Err(NetError::Status(status));
	}
	response
		.body_mut()
		.with_config()
		.limit(MAX_BODY)
		.read_to_vec()
		.map_err(|e| NetError::Transport(e.to_string()))
}

#[cfg(test)]
mod tests;

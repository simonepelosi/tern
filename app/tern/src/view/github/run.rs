//! An Actions run's page (`Target::Run`): its header (outcome, title, the
//! facts of the run, Re-run jobs or Cancel run), a sidebar of its jobs
//! (folded into a job menu in narrow panes), and either the run's summary
//! (its jobs, annotations and artifacts) or one job: its steps as an
//! accordion, an open step showing its part of the job's log ([`log`]).
//!
//! A run in progress asks again every [`super::FRESH_LIVE`]; a job's log
//! exists only once the job finished, so a running job shows its steps
//! live and says when its log will come.

mod log;

use std::rc::Rc;

use stencil_hash::HashMap;
use stencil_i18n::tr;
use stencil_kit::{FieldAction, MenuItem, SearchField};
use stencil_ui::{Document, Event, EventKind, Key, NodeId, ScrollBlock, ui};
use tern_icons::Icon;

use self::log::{Body, Lines, Text};
use super::{Tern, parts};
use crate::{
	github::{
		Act, Fail, Query, Repo, RunFilter, Target,
		model::{Annotation, Artifact, Job, Outcome, RepoInfo, RunDetail, Step},
		query::Answer,
	},
	view::git::avatar::AuthorAvatar,
};

/// A run page's own state: what was opened or folded by hand, the shown
/// job's shaped log, and the job view's find.
#[derive(Default)]
pub(super) struct State {
	/// Steps opened (`true`) or folded by hand, by job and step number;
	/// the rest follow the default (a failed step opens).
	steps:     HashMap<(u64, u32), bool>,
	/// The groups opened in each job's log part, by their line.
	groups:    HashMap<(u64, usize), Vec<u32>>,
	/// The shown job's log, shaped.
	text:      Option<(u64, Rc<Text>)>,
	/// How many logs were shaped (each shaping's generation).
	era:       u64,
	/// Moves whenever a fold, the timestamps or the find change.
	rev:       u64,
	/// Log timestamps show.
	stamps:    bool,
	/// The job view's find.
	find:      Find,
	/// The block's ⌘F reaches the find.
	keys:      bool,
	/// The job whose log the page last landed on (scrolled to its error).
	landed:    u64,
	/// The log line to scroll to on the next draw, by part.
	reveal:    Option<(usize, u32)>,
	/// That line's row in its part's list, once drawn.
	reveal_at: Option<(usize, usize)>,
}

/// The job view's find: what it looks for and where it found it.
#[derive(Default)]
struct Find {
	/// Its field shows.
	open:  bool,
	/// The text typed.
	query: String,
	/// The job its hits are in.
	job:   u64,
	/// Every line holding the text, as log part and line.
	hits:  Vec<(usize, u32)>,
	/// The hit it is at.
	at:    usize,
	/// The field takes focus on the next draw.
	focus: bool,
}

impl State {
	/// Whether job `job`'s step `step` (which came out `outcome`) is open.
	fn open(&self, job: u64, step: u32, outcome: Outcome) -> bool {
		self
			.steps
			.get(&(job, step))
			.copied()
			.unwrap_or(outcome == Outcome::Failure)
	}
}

/// The page state of GitHub block `id`.
fn state(app: &mut Tern, id: u64) -> Option<&mut State> {
	app.stage
		.registered_mut::<super::GitHubView>(id)
		.map(|v| &mut v.run)
}

/// Draws run page `target` into `host` for GitHub block `id` (the block's
/// sync, once the run's answer is in).
pub(super) fn sync(app: &mut Tern, id: u64, host: NodeId, target: &Target) {
	let Target::Run { repo, id: run, job } = target else {
		return;
	};
	let main = Query::Run(repo.clone(), *run);
	let Some(data) = app.github.slot(&main).and_then(|s| s.data.clone()) else {
		return;
	};
	let Some(detail) = RunDetail::of(&data) else {
		return;
	};
	let now = app.ui.now;
	if !detail.run.outcome().done() || detail.jobs.iter().any(|j| !j.outcome().done()) {
		app.github.want(&main, now, super::FRESH_LIVE);
		super::again_in(app, id, super::FRESH_LIVE);
	}
	let can_write = app
		.github
		.get::<RepoInfo>(&Query::Repo(repo.clone()))
		.is_some_and(RepoInfo::can_write);
	wire_keys(app, id, host);
	let shown = job.and_then(|j| detail.jobs.iter().find(|x| x.id == j));
	let head = header(app, repo, detail, can_write);
	let side = sidebar(repo, detail, shown.map(|j| j.id));
	let pick = side.iter().find(|r| r.on).cloned();
	let summary = shown.is_none().then(|| summary(repo, detail));
	let job_view = shown
		.and_then(|j| job_view(app, id, repo, detail, j, can_write))
		.map(|view| JobView { menu: side.clone(), ..view });
	let on_job = job_view.is_some();
	let workflow_file = format!("{}/blob/{}/{}", repo.url(), detail.run.head_sha, detail.run.path);
	let run_id = *run;
	let repo_ = repo.clone();
	let menu_rows = side.clone();
	ui!(retain &mut app.ui, host =>
		<div class="ghr" class:on-job={on_job}>
			<header class="ghr-top">
				<div class="ghr-title-row">
					<span class={format!("gh-tone ghr-glyph {}", head.tone)} title={head.word.clone()}><i:{head.icon}/></span>
					<h1 class="ghr-title">{head.title.clone()}</h1>
					<div class="ghr-acts">
						if head.rerun {
							<button class="btn sm ghr-act" class:busy={head.busy} type="button" disabled={head.busy}
								aria-haspopup="menu"
								on:click={{
									let repo = repo_.clone();
									let failed = head.failed;
									move |doc: &mut Document, ev: &mut Event| {
										let anchor = ev.current;
										let repo = repo.clone();
										crate::view::defer(doc, move |app| rerun_menu(app, repo, run_id, failed, anchor));
									}
								}}>
								<i:refresh/>
								<span>{if head.busy { tr!("github_run.rerunning") } else { tr!("github_run.rerun") }}</span>
								<i:chev/>
							</button>
						}
						if head.cancel {
							<button class="btn sm ghr-act" class:busy={head.busy} type="button" disabled={head.busy}
								on:click={{
									let repo = repo_.clone();
									move |doc: &mut Document, _: &mut Event| {
										let act = Act::Cancel { repo: repo.clone(), run: run_id };
										crate::view::defer(doc, move |app| super::act(app, act));
									}
								}}>
								<i:circle-stop/>
								<span>{if head.busy { tr!("github_run.cancelling") } else { tr!("github_run.cancel") }}</span>
							</button>
						}
					</div>
				</div>
				<div class="ghr-facts">
					<span class="ghr-fact ghr-link" data-href={head.workflow_url.clone()}>
						<span class="ghr-strong">{head.workflow.clone()}</span>
						<span class="gh-num">{format!("#{}", head.number)}</span>
					</span>
					if let Some(attempt) = head.attempt.clone() {
						<span class="ghr-fact">{attempt}</span>
					}
					<span class="ghr-fact">
						<span>{head.trigger.clone()}</span>
						if let Some((label, url)) = head.pull.clone() {
							<span class="ghr-link ghr-strong gh-num" data-href={url}>{label}</span>
						}
					</span>
					if let Some(av) = head.avatar.clone() {
						<span class="ghr-fact ghr-who ghr-link" data-href={head.actor_url.clone()}>
							<AuthorAvatar props={av}/>
							<span class="ghr-strong">{head.actor.clone()}</span>
						</span>
					}
					if !head.branch.is_empty() {
						<span class="ghr-branch ghr-link" data-href={head.branch_url.clone()} title={head.branch.clone()}>
							<i:branch/><span class="nm">{head.branch.clone()}</span>
						</span>
					}
					<span class="gh-sha ghr-link" data-href={head.commit_url.clone()} title={head.sha.clone()}>
						{head.sha.chars().take(7).collect::<String>()}</span>
					<span class="ghr-fact gh-num">{head.took.clone()}</span>
					<span class="ghr-fact" title={head.date.clone()}>{head.ago.clone()}</span>
				</div>
			</header>
			<div class="ghr-body">
				<nav class="ghr-side" aria-label={tr!("github_run.jobs")}>
					for row in side.iter().take(1), key = row.key {
						<div class="ghr-jrow" class:on={row.on} role="link"
							aria-current={if row.on { Some("page") } else { None }}
							data-href={row.url.clone()}>
							<span class="gh-tone"><i:{row.icon}/></span>
							<span class="nm">{row.name.clone()}</span>
						</div>
					}
					<div class="ghr-side-h">{tr!("github_run.jobs")}</div>
					for row in side.iter().skip(1), key = row.key {
						<div class="ghr-jrow" class:on={row.on} role="link"
							aria-current={if row.on { Some("page") } else { None }}
							data-href={row.url.clone()}>
							<span class={format!("gh-tone {}", row.tone)}><i:{row.icon}/></span>
							<span class="nm">{row.name.clone()}</span>
							<span class="ghr-dur gh-num">{row.took.clone()}</span>
						</div>
					}
					<span class="ghr-side-sp"/>
					<div class="ghr-jrow ghr-file" role="link" data-href={workflow_file.clone()}
						title={detail.run.path.clone()}>
						<span class="gh-tone"><i:file-code/></span>
						<span class="nm">{tr!("github_run.workflow_file")}</span>
					</div>
				</nav>
				<main class="ghr-main">
					if let Some(cur) = pick.clone() {
						<button class="btn sm ghr-pick" type="button" aria-haspopup="menu"
							on:click={{
								let rows = menu_rows.clone();
								move |doc: &mut Document, ev: &mut Event| {
									let anchor = ev.current;
									let rows = rows.clone();
									crate::view::defer(doc, move |app| job_menu(app, id, rows, anchor));
								}
							}}>
							<span class={format!("gh-tone {}", cur.tone)}><i:{cur.icon}/></span>
							<span class="nm">{cur.name.clone()}</span>
							<i:chev/>
						</button>
					}
					if let Some(sum) = summary {
						{|doc, parent| draw_summary(doc, parent, sum)}
					}
					if let Some(view) = job_view {
						{|doc, parent| draw_job(doc, parent, id, view)}
					}
				</main>
			</div>
		</div>
	);
	reveal_and_focus(app, id, host);
}

/// What the header shows.
struct Head {
	/// The run's outcome glyph, tone class and word.
	icon:         Icon,
	tone:         &'static str,
	word:         String,
	/// The run's title.
	title:        String,
	/// Its workflow's name and number among its runs.
	workflow:     String,
	number:       u64,
	/// Its workflow's runs, in this block.
	workflow_url: String,
	/// `Attempt 2` past the first.
	attempt:      Option<String>,
	/// What triggered it, and the pull request it ran for.
	trigger:      String,
	pull:         Option<(String, String)>,
	/// Who triggered it: login, avatar, profile.
	actor:        String,
	avatar:       Option<AuthorAvatar>,
	actor_url:    String,
	/// Its branch (`owner:branch` from a fork) and where it is.
	branch:       String,
	branch_url:   String,
	/// Its commit and where it is.
	sha:          String,
	commit_url:   String,
	/// How it went and for how long (`Failed in 11m 34s`).
	took:         String,
	/// When it was made, relative and as a date.
	ago:          String,
	date:         String,
	/// Re-run jobs shows (a finished run the viewer may write to), Cancel
	/// run shows (a running one), one of them is busy; failed jobs exist.
	rerun:        bool,
	cancel:       bool,
	busy:         bool,
	failed:       bool,
}

/// The header of run `detail`.
fn header(app: &Tern, repo: &Repo, detail: &RunDetail, can_write: bool) -> Head {
	let run = &detail.run;
	let outcome = run.outcome();
	let (icon, tone) = parts::outcome_glyph(outcome);
	let file = run.path.rsplit('/').next().unwrap_or(&run.path).to_owned();
	let workflow_url = Target::Runs {
		repo:   repo.clone(),
		filter: RunFilter { workflow: file.clone(), ..RunFilter::default() },
	}
	.url();
	let pull = run.pull_requests.first().map(|p| {
		let target = Target::Pull {
			repo:   repo.clone(),
			number: p.number,
			tab:    crate::github::PullTab::default(),
		};
		(format!("#{}", p.number), target.url())
	});
	let trigger = match run.event.as_str() {
		"pull_request" | "pull_request_target" => tr!("github_run.via_pull").into_owned(),
		"push" => tr!("github_run.via_push").into_owned(),
		"schedule" => tr!("github_run.via_schedule").into_owned(),
		"workflow_dispatch" => tr!("github_run.via_manual").into_owned(),
		other => tr!("github_run.via", event = other.replace('_', " ")),
	};
	let actor = run
		.triggering_actor
		.as_ref()
		.or(run.actor.as_ref())
		.map_or_default(|a| a.login.clone());
	let head_repo = run.head_repository.as_ref().map(|r| r.full_name.as_str());
	let branch_name = run.head_branch.clone().unwrap_or_default();
	let (branch, branch_url) = match head_repo {
		Some(full) if full != repo.to_string() && !branch_name.is_empty() => (
			format!("{}:{branch_name}", full.split('/').next().unwrap_or(full)),
			format!("https://github.com/{full}/tree/{branch_name}"),
		),
		_ => (branch_name.clone(), format!("{}/tree/{branch_name}", repo.url())),
	};
	let live = !outcome.done();
	let busy = app.github.acting(|a| {
		matches!(a, Act::Rerun { run: r, .. } | Act::RerunJob { run: r, .. } | Act::Cancel { run: r, .. } if *r == run.id)
	});
	let took =
		parts::took(run.run_started_at.as_deref(), (!live).then_some(run.updated_at.as_str()));
	Head {
		icon,
		tone,
		word: parts::outcome_word(outcome).into_owned(),
		title: run.display_title.clone(),
		workflow: run.name.clone().unwrap_or(file),
		number: run.run_number,
		workflow_url,
		attempt: (run.run_attempt > 1).then(|| tr!("github_run.attempt", number = run.run_attempt)),
		trigger,
		pull,
		avatar: (!actor.is_empty()).then(|| parts::avatar(app, &actor, "sm")),
		actor_url: format!("https://github.com/{actor}"),
		actor,
		branch,
		branch_url,
		sha: run.head_sha.clone(),
		commit_url: format!("{}/commit/{}", repo.url(), run.head_sha),
		took: took_word(outcome, took),
		ago: parts::ago(&run.created_at),
		date: parts::date(&run.created_at),
		rerun: can_write && !live,
		cancel: can_write && live,
		busy,
		failed: detail.jobs.iter().any(|j| j.outcome() == Outcome::Failure),
	}
}

/// How something came out and for how long: `Succeeded in 2m 12s`,
/// `Failed in 11m 34s`, `Running for 4m 2s`, `Queued`.
fn took_word(outcome: Outcome, took: Option<String>) -> String {
	let Some(took) = took else {
		return match outcome {
			Outcome::Pending => tr!("github_run.queued").into_owned(),
			other => parts::outcome_word(other).into_owned(),
		};
	};
	match outcome {
		Outcome::Success => tr!("github_run.took.success", took = took),
		Outcome::Failure => tr!("github_run.took.failure", took = took),
		Outcome::Cancelled => tr!("github_run.took.cancelled", took = took),
		Outcome::Pending => tr!("github_run.took.pending", took = took),
		Outcome::Neutral => tr!("github_run.took.neutral", took = took),
		Outcome::Skipped => tr!("github_run.took.skipped").into_owned(),
		Outcome::ActionRequired => tr!("github_run.took.action_required").into_owned(),
	}
}

/// A row of the jobs sidebar (and the narrow job menu): the summary (key
/// 0) or a job.
#[derive(Clone)]
struct SideRow {
	/// 0 for the summary, else the job's id.
	key:  u64,
	/// Its glyph and tone.
	icon: Icon,
	tone: &'static str,
	/// Its name.
	name: String,
	/// How long it ran.
	took: String,
	/// Where it goes.
	url:  String,
	/// It is the one shown.
	on:   bool,
}

/// The sidebar's rows: Summary, then each job.
fn sidebar(repo: &Repo, detail: &RunDetail, shown: Option<u64>) -> Vec<SideRow> {
	let run = detail.run.id;
	let summary = SideRow {
		key:  0,
		icon: Icon::Home,
		tone: "",
		name: tr!("github_run.summary").into_owned(),
		took: String::new(),
		url:  Target::Run { repo: repo.clone(), id: run, job: None }.url(),
		on:   shown.is_none(),
	};
	std::iter::once(summary)
		.chain(detail.jobs.iter().map(|job| {
			let (icon, tone) = glyph(&job.status, job.outcome());
			SideRow {
				key: job.id,
				icon,
				tone,
				name: job.name.clone(),
				took: job_took(job),
				url: Target::Run { repo: repo.clone(), id: run, job: Some(job.id) }.url(),
				on: shown == Some(job.id),
			}
		}))
		.collect()
}

/// How long job `job` ran (to now while it runs); empty before it started.
fn job_took(job: &Job) -> String {
	if job.outcome() == Outcome::Skipped || waits(&job.status) {
		return String::new();
	}
	parts::took(job.started_at.as_deref(), job.completed_at.as_deref()).unwrap_or_default()
}

/// Whether a job or step in `status` waits to start (GitHub stamps a
/// queued job's start with its creation).
fn waits(status: &str) -> bool {
	matches!(status, "queued" | "pending" | "waiting" | "requested")
}

/// A job's or step's glyph and tone: one waiting to start is a still gray
/// ring, the running one spins.
fn glyph(status: &str, outcome: Outcome) -> (Icon, &'static str) {
	if outcome == Outcome::Pending && waits(status) {
		(Icon::CircleDashed, "")
	} else {
		parts::outcome_glyph(outcome)
	}
}

/// The narrow pane's job menu: Summary and every job, the shown one
/// checked.
fn job_menu(app: &mut Tern, id: u64, rows: Vec<SideRow>, anchor: NodeId) {
	let mut items = Vec::with_capacity(rows.len() + 1);
	for (i, row) in rows.into_iter().enumerate() {
		if i == 1 {
			items.push(MenuItem::separator());
		}
		let url = row.url.clone();
		items.push(MenuItem::new(row.name).radio(row.on).on_click(move |doc| {
			let url = url.clone();
			crate::view::defer(doc, move |app| {
				if let Some(target) = Target::parse(&url) {
					super::navigate(app, id, target);
				}
			});
		}));
	}
	super::super::menus::toggle_below(app, anchor, items);
}

/// The Re-run jobs menu: every job, or only the failed ones.
fn rerun_menu(app: &mut Tern, repo: Repo, run: u64, failed: bool, anchor: NodeId) {
	let act = move |failed: bool| {
		let repo = repo.clone();
		move |doc: &mut Document| {
			let act = Act::Rerun { repo: repo.clone(), run, failed };
			crate::view::defer(doc, move |app| super::act(app, act));
		}
	};
	let items = vec![
		MenuItem::new(tr!("github_run.rerun_all"))
			.lead(Icon::Refresh)
			.on_click(act(false)),
		MenuItem::new(tr!("github_run.rerun_failed"))
			.lead(Icon::XCircle)
			.disabled(!failed)
			.on_click(act(true)),
	];
	super::super::menus::toggle_below(app, anchor, items);
}

/// What the summary shows.
struct Summary {
	/// The jobs, as cards.
	jobs:        Vec<SideRow>,
	/// The annotations, grouped by job.
	annotations: Vec<AnnGroup>,
	/// How many annotations of each level (`2 errors · 1 warning`).
	tally:       String,
	/// The artifacts.
	artifacts:   Vec<ArtRow>,
}

/// One job's annotations.
struct AnnGroup {
	/// The job's id, glyph, tone, name and page.
	key:  u64,
	icon: Icon,
	tone: &'static str,
	name: String,
	url:  String,
	/// Its annotations.
	rows: Vec<AnnRow>,
}

/// An annotation as the summary shows it.
struct AnnRow {
	/// Its glyph, tone and level's word.
	icon:  Icon,
	tone:  &'static str,
	level: String,
	/// Its title (may be empty).
	title: String,
	/// What it says.
	text:  String,
	/// Where it points (`src/a.rs:12`) and its address; empty on none.
	place: String,
	url:   String,
}

/// An artifact as the summary shows it.
struct ArtRow {
	/// Its id, name and size.
	key:     u64,
	name:    String,
	size:    String,
	/// It expired.
	expired: bool,
	/// Its page.
	url:     String,
}

/// The summary of run `detail`.
fn summary(repo: &Repo, detail: &RunDetail) -> Summary {
	let run = &detail.run;
	let mut jobs = sidebar(repo, detail, None);
	jobs.remove(0);
	let mut groups: Vec<AnnGroup> = Vec::new();
	let mut counts = [0usize; 3];
	for (job_id, a) in &detail.annotations {
		let level = level(a);
		counts[level] += 1;
		if groups.last().is_none_or(|g| g.key != *job_id) {
			let job = detail.jobs.iter().find(|j| j.id == *job_id);
			let (icon, tone) = parts::outcome_glyph(job.map_or(Outcome::Neutral, Job::outcome));
			groups.push(AnnGroup {
				key: *job_id,
				icon,
				tone,
				name: job.map_or_default(|j| j.name.clone()),
				url: Target::Run { repo: repo.clone(), id: run.id, job: Some(*job_id) }.url(),
				rows: Vec::new(),
			});
		}
		let (icon, tone, word) = match level {
			0 => (Icon::XCircle, "bad", tr!("github_run.level.failure")),
			1 => (Icon::Warn, "ask", tr!("github_run.level.warning")),
			_ => (Icon::Info, "", tr!("github_run.level.notice")),
		};
		// `.github` stands for no file: the job's own messages.
		let on_file = !a.path.is_empty() && a.path != ".github";
		let place = if on_file {
			format!("{}:{}", a.path, a.start_line)
		} else {
			String::new()
		};
		let url = if on_file {
			format!("{}/blob/{}/{}#L{}", repo.url(), run.head_sha, a.path, a.start_line)
		} else {
			String::new()
		};
		if let Some(group) = groups.last_mut() {
			group.rows.push(AnnRow {
				icon,
				tone,
				level: word.into_owned(),
				title: a.title.clone().unwrap_or_default(),
				text: a.message.trim_end().to_owned(),
				place,
				url,
			});
		}
	}
	let tally = [
		(counts[0], "github_run.errors"),
		(counts[1], "github_run.warnings"),
		(counts[2], "github_run.notices"),
	]
	.into_iter()
	.filter(|(n, _)| *n > 0)
	.map(|(n, key)| match key {
		"github_run.errors" => tr!("github_run.errors", count = n),
		"github_run.warnings" => tr!("github_run.warnings", count = n),
		_ => tr!("github_run.notices", count = n),
	})
	.collect::<Vec<_>>()
	.join(" · ");
	let artifacts = detail
		.artifacts
		.iter()
		.map(|a| art_row(repo, run.id, a))
		.collect();
	Summary { jobs, annotations: groups, tally, artifacts }
}

/// An annotation's level: 0 an error, 1 a warning, 2 a notice.
fn level(a: &Annotation) -> usize {
	match a.annotation_level.to_ascii_lowercase().as_str() {
		"failure" | "error" => 0,
		"warning" => 1,
		_ => 2,
	}
}

/// Artifact `a` of run `run` as a row.
fn art_row(repo: &Repo, run: u64, a: &Artifact) -> ArtRow {
	ArtRow {
		key:     a.id,
		name:    a.name.clone(),
		size:    stencil_editor::human_size(a.size_in_bytes),
		expired: a.expired,
		url:     format!("{}/actions/runs/{run}/artifacts/{}", repo.url(), a.id),
	}
}

/// Draws the summary into `parent`; returns its root.
fn draw_summary(doc: &mut Document, parent: NodeId, sum: Summary) -> NodeId {
	let count = sum.jobs.len();
	ui!(retain doc, parent =>
		<div class="ghr-sum">
			<section class="ghr-sec">
				<h2 class="ghr-h">{tr!("github_run.jobs")}<span class="ghr-h-n gh-num">{count}</span></h2>
				<div class="ghr-cards">
					for job in sum.jobs.iter(), key = job.key {
						<div class="ghr-card" role="link" data-href={job.url.clone()}>
							<span class={format!("gh-tone {}", job.tone)}><i:{job.icon}/></span>
							<span class="nm">{job.name.clone()}</span>
							<span class="ghr-dur gh-num">{job.took.clone()}</span>
						</div>
					}
				</div>
			</section>
			if !sum.annotations.is_empty() {
				<section class="ghr-sec">
					<h2 class="ghr-h">{tr!("github_run.annotations")}<span class="ghr-h-sub">{sum.tally.clone()}</span></h2>
					<div class="ghr-box">
						for group in sum.annotations.iter(), key = group.key {
							<div class="ghr-agroup">
								<div class="ghr-ajob ghr-link" role="link" data-href={group.url.clone()}>
									<span class={format!("gh-tone {}", group.tone)}><i:{group.icon}/></span>
									<span class="nm">{group.name.clone()}</span>
								</div>
								for (i, a) in group.rows.iter().enumerate(), key = i {
									<div class="ghr-ann">
										<span class={format!("gh-tone {}", a.tone)} role="img" aria-label={a.level.clone()}><i:{a.icon}/></span>
										<div class="ghr-ann-b">
											if !a.title.is_empty() {
												<div class="ghr-ann-t">{a.title.clone()}</div>
											}
											<pre class="ghr-ann-msg">{a.text.clone()}</pre>
											if !a.place.is_empty() {
												<span class="ghr-ann-at" role="link" data-href={a.url.clone()}>{a.place.clone()}</span>
											}
										</div>
									</div>
								}
							</div>
						}
					</div>
				</section>
			}
			if !sum.artifacts.is_empty() {
				<section class="ghr-sec">
					<h2 class="ghr-h">{tr!("github_run.artifacts")}<span class="ghr-h-sub">{tr!("github_run.artifacts_sub")}</span></h2>
					<div class="ghr-box">
						<div class="ghr-art ghr-art-h" aria-hidden="true">
							<span class="nm">{tr!("github_run.name")}</span>
							<span class="ghr-size">{tr!("github_run.size")}</span>
						</div>
						for a in sum.artifacts.iter(), key = a.key {
							<div class="ghr-art" class:expired={a.expired} role="link"
								data-href={(!a.expired).then(|| a.url.clone())}>
								<span class="ghr-art-ico"><i:package/></span>
								<span class="nm">{a.name.clone()}</span>
								<span class="ghr-size gh-num">
									{if a.expired { tr!("github_run.expired").into_owned() } else { a.size.clone() }}
								</span>
							</div>
						}
					</div>
				</section>
			}
		</div>
	)
}

/// What the job view shows.
struct JobView {
	/// The run and the job.
	run:     u64,
	job:     u64,
	/// The job's glyph, tone, name and how it went (`Failed in 4m 12s`).
	icon:    Icon,
	tone:    &'static str,
	name:    String,
	took:    String,
	/// Its runner and the labels it was picked by.
	runner:  String,
	labels:  Vec<String>,
	/// Re-run job shows; a change of the run is busy.
	rerun:   bool,
	busy:    bool,
	/// Its repository.
	repo:    Repo,
	/// Timestamps show.
	stamps:  bool,
	/// The find: open, its text, `3 of 12`.
	find:    bool,
	query:   String,
	count:   String,
	/// Steps, each with what its open log area shows.
	steps:   Vec<StepView>,
	/// It has no steps yet: waiting for a runner.
	waiting: bool,
	/// Its log's query (Try again asks it again).
	log:     Query,
	/// It finished (so has a log).
	done:    bool,
	/// The narrow pane's job menu: Summary and every job.
	menu:    Vec<SideRow>,
}

/// A step as the job view shows it.
struct StepView {
	/// Its number in the job.
	number: u32,
	/// Its glyph, tone, name and duration.
	icon:   Icon,
	tone:   &'static str,
	name:   String,
	took:   String,
	/// Its log area, while open.
	body:   Option<Body>,
}

/// Gathers job `job` of `detail`'s view, asking for its log once it
/// finished; `None` when the block's view is gone.
fn job_view(
	app: &mut Tern,
	id: u64,
	repo: &Repo,
	detail: &RunDetail,
	job: &Job,
	can_write: bool,
) -> Option<JobView> {
	let run = detail.run.id;
	let done = job.outcome().done();
	let log_q = Query::Log { repo: repo.clone(), run, job: job.id };
	if done {
		app.github.want(&log_q, app.ui.now, f64::INFINITY);
	}
	let slot = app.github.slot(&log_q).cloned().unwrap_or_default();
	let busy = app.github.acting(|a| {
		matches!(a, Act::Rerun { run: r, .. } | Act::RerunJob { run: r, .. } | Act::Cancel { run: r, .. } if *r == run)
	});
	let state = state(app, id)?;
	// Shape the log once per answer.
	let text = match (&slot.data, &state.text) {
		(Some(data), Some((j, text))) if *j == job.id && text.reads(data) => Some(Rc::clone(text)),
		(Some(data), _) => {
			state.era += 1;
			let text = Text::new(std::sync::Arc::clone(data), state.era).map(Rc::new);
			state.text = text.clone().map(|t| (job.id, t));
			text
		},
		(None, _) => None,
	};
	if state.find.job != job.id {
		state.find = Find::default();
		state.find.job = job.id;
	}
	let names: Vec<&str> = job.steps.iter().map(|s| s.name.as_str()).collect();
	let parts: Vec<&str> = text
		.as_ref()
		.map_or_default(|t| t.log().steps.iter().map(|s| s.name.as_str()).collect());
	// Steps that wrote a log: those that ran.
	let ran: Vec<usize> = job
		.steps
		.iter()
		.enumerate()
		.filter(|(_, s)| ran(s))
		.map(|(i, _)| i)
		.collect();
	let ran_names: Vec<&str> = ran.iter().map(|&i| names[i]).collect();
	let matched = log::match_steps(&ran_names, &parts);
	let part_of = |i: usize| ran.iter().position(|&r| r == i).and_then(|p| matched[p]);
	let find_lc: Rc<str> = Rc::from(state.find.query.to_lowercase().as_str());
	let at = state.find.hits.get(state.find.at).copied();
	let fail = slot.fail.clone().filter(|_| slot.data.is_none());
	let mut steps = Vec::with_capacity(job.steps.len());
	// The first visit to a failed job's log lands on its first error.
	if state.landed != job.id
		&& let Some(text) = &text
	{
		state.landed = job.id;
		let failed = job
			.steps
			.iter()
			.position(|s| s.outcome() == Outcome::Failure);
		if let Some(part) = failed.and_then(part_of)
			&& let Some(line) = text.parts[part]
				.iter()
				.position(|l| l.kind == log::Kind::Error)
		{
			aim(state, part, u32::try_from(line).unwrap_or_default());
		}
	}
	// The find's hit shows: its step and group open while it is there.
	let hit = state
		.find
		.hits
		.get(state.find.at)
		.copied()
		.filter(|_| state.find.open);
	let hit_group =
		hit.and_then(|(p, l)| Some((p, log::group_of(text.as_ref()?.parts.get(p)?, l)?)));
	let reveal = state.reveal.take();
	for (i, step) in job.steps.iter().enumerate() {
		let outcome = step.outcome();
		let (icon, tone) = glyph(&step.status, outcome);
		let part = part_of(i);
		let open =
			state.open(job.id, step.number, outcome) || (part.is_some() && part == hit.map(|h| h.0));
		let body = open.then(|| {
			if !done {
				return Body::Later;
			}
			if let Some(fail) = &fail {
				return Body::Failed(match fail {
					Fail::Gh(why) => why.trim().to_owned(),
					_ => String::new(),
				});
			}
			let Some(text) = &text else {
				return Body::Loading;
			};
			let Some(part) = part else {
				return Body::Empty;
			};
			let mut open_groups = state
				.groups
				.get(&(job.id, part))
				.cloned()
				.unwrap_or_default();
			if let Some((p, g)) = hit_group
				&& p == part
				&& !open_groups.contains(&g)
			{
				open_groups.push(g);
			}
			let rows = log::rows(&text.parts[part], |g| open_groups.contains(&g));
			if let Some((p, line)) = reveal
				&& p == part
				&& let Ok(index) = rows.binary_search(&line)
			{
				state.reveal_at = Some((part, index));
			}
			let toggle_job = job.id;
			Body::Lines(Lines {
				text: Rc::clone(text),
				part,
				rows: Rc::new(rows),
				open: Rc::new(open_groups),
				find: Rc::clone(&find_lc),
				at: at.filter(|(p, _)| *p == part).map(|(_, l)| l),
				rev: state.rev,
				toggle: Rc::new(move |doc: &mut Document, line: u32| {
					crate::view::defer(doc, move |app| fold_group(app, id, toggle_job, part, line));
				}),
			})
		});
		steps.push(StepView {
			number: step.number,
			icon,
			tone,
			name: step.name.clone(),
			took: if outcome == Outcome::Skipped {
				String::new()
			} else {
				parts::took(step.started_at.as_deref(), step.completed_at.as_deref())
					.unwrap_or_default()
			},
			body,
		});
	}
	let count = match (state.find.query.is_empty(), state.find.hits.len()) {
		(true, _) => String::new(),
		(false, 0) => tr!("github_run.find_none").into_owned(),
		(false, n) => tr!("github_run.find_count", at = state.find.at + 1, count = n),
	};
	let (icon, tone) = glyph(&job.status, job.outcome());
	let mut runner = job.runner_name.clone().unwrap_or_default();
	if runner.is_empty() && !done {
		runner = tr!("github_run.waiting_runner").into_owned();
	}
	Some(JobView {
		run,
		job: job.id,
		icon,
		tone,
		name: job.name.clone(),
		took: took_word(
			job.outcome(),
			(!waits(&job.status))
				.then(|| parts::took(job.started_at.as_deref(), job.completed_at.as_deref()))
				.flatten(),
		),
		done,
		menu: Vec::new(),
		runner,
		labels: job.labels.clone(),
		rerun: can_write && done,
		busy,
		repo: repo.clone(),
		stamps: state.stamps,
		find: state.find.open,
		query: state.find.query.clone(),
		count,
		steps,
		waiting: job.steps.is_empty(),
		log: log_q,
	})
}

/// Whether step `s` ran (so wrote a part of its job's log).
fn ran(s: &Step) -> bool {
	s.outcome().done() && s.outcome() != Outcome::Skipped && s.started_at.is_some()
}

/// Draws job view `view` of GitHub block `id` into `parent`; returns its
/// root.
fn draw_job(doc: &mut Document, parent: NodeId, id: u64, view: JobView) -> NodeId {
	let JobView { run, job, repo, log: log_q, menu, .. } = &view;
	let (run, job, menu) = (*run, *job, menu.clone());
	let done = view.done;
	let rerun_job = Act::RerunJob { repo: repo.clone(), run, job };
	let retry: Rc<dyn Fn(&mut Document)> = {
		let q = log_q.clone();
		Rc::new(move |doc: &mut Document| {
			let q = q.clone();
			crate::view::defer(doc, move |app| {
				app.github.reload(&q);
				app.render();
			});
		})
	};
	let stamps_label = if view.stamps {
		tr!("github_run.hide_times")
	} else {
		tr!("github_run.show_times")
	};
	ui!(retain doc, parent =>
		<div class="ghr-job" class:stamps={view.stamps}>
			<div class="ghr-jtop">
			<div class="ghr-jhead">
				<span class={format!("gh-tone ghr-glyph {}", view.tone)}><i:{view.icon}/></span>
				<div class="ghr-jt">
					<h2 class="ghr-jname">
						<button class="ghr-jname-b" type="button" aria-haspopup="menu"
							on:click={move |doc: &mut Document, ev: &mut Event| {
								let anchor = ev.current;
								let rows = menu.clone();
								crate::view::defer(doc, move |app| job_menu(app, id, rows, anchor));
							}}>
							<span>{view.name.clone()}</span><i:chev/>
						</button>
					</h2>
					<div class="ghr-jsub">
						<span class="gh-num">{view.took.clone()}</span>
						if !view.runner.is_empty() {
							<span class="ghr-runner">{view.runner.clone()}</span>
						}
						for (i, label) in view.labels.iter().enumerate(), key = i {
							<span class="ghr-runner-l">{label.clone()}</span>
						}
					</div>
				</div>
				<div class="ghr-jacts">
					if done {
						<button class="icon-btn ghr-ib" class:on={view.stamps} type="button"
							aria-pressed={if view.stamps { "true" } else { "false" }}
							aria-label={stamps_label.clone()} title={stamps_label}
							on:click={move |doc: &mut Document, _: &mut Event| {
								crate::view::defer(doc, move |app| toggle_stamps(app, id));
							}}><i:clock/></button>
						<button class="icon-btn ghr-ib" class:on={view.find} type="button"
							aria-pressed={if view.find { "true" } else { "false" }}
							aria-label={tr!("github_run.find")}
							title={super::super::git::spelled(&tr!("github_run.find"), "cmd+f")}
							on:click={move |doc: &mut Document, _: &mut Event| {
								crate::view::defer(doc, move |app| toggle_find(app, id));
							}}><i:search/></button>
					}
					if view.rerun {
						<button class="icon-btn ghr-ib" class:busy={view.busy} type="button" disabled={view.busy}
							aria-label={tr!("github_run.rerun_job")} title={tr!("github_run.rerun_job")}
							on:click={move |doc: &mut Document, _: &mut Event| {
								let act = rerun_job.clone();
								crate::view::defer(doc, move |app| super::act(app, act));
							}}><i:refresh/></button>
					}
				</div>
			</div>
			if view.find {
				<div class="ghr-find">
					<SearchField class="ghr-find-f" sm claim_empty_escape={true}
						placeholder={tr!("github_run.find_in_log")} value={view.query.as_str()}
						on:action={move |doc, _, action: &FieldAction| {
							let action = action.clone();
							crate::view::defer(doc, move |app| match action {
								FieldAction::Input(text) => find(app, id, &text),
								FieldAction::Submit(_) => step_find(app, id, true),
								FieldAction::Escape => toggle_find(app, id),
							});
							true
						}}/>
					<span class="ghr-find-n gh-num">{view.count.clone()}</span>
					<button class="icon-btn ghr-ib" type="button" aria-label={tr!("github_run.find_prev")}
						title={tr!("github_run.find_prev")}
						on:click={move |doc: &mut Document, _: &mut Event| {
							crate::view::defer(doc, move |app| step_find(app, id, false));
						}}><i:chev-up/></button>
					<button class="icon-btn ghr-ib" type="button" aria-label={tr!("github_run.find_next")}
						title={tr!("github_run.find_next")}
						on:click={move |doc: &mut Document, _: &mut Event| {
							crate::view::defer(doc, move |app| step_find(app, id, true));
						}}><i:chev/></button>
				</div>
			}
			</div>
			<div class="ghr-steps">
				if view.waiting {
					<div class="ghr-log-note"><i:clock/><span>{tr!("github_run.waiting_runner")}</span></div>
				} else if !done {
					<div class="ghr-log-note"><i:clock/><span>{tr!("github_run.logs_later")}</span></div>
				}
				for step in view.steps.into_iter(), key = job.wrapping_mul(1024).wrapping_add(u64::from(step.number)) {
					<div class="ghr-step" class:open={step.body.is_some()}>
						<button class="ghr-srow" class:flat={!done} type="button" disabled={!done}
							aria-expanded={if step.body.is_some() { "true" } else { "false" }}
							on:click={{
								let number = step.number;
								let open = step.body.is_some();
								move |doc: &mut Document, _: &mut Event| {
									crate::view::defer(doc, move |app| open_step(app, id, job, number, !open));
								}
							}}>
							<span class="ghr-chev" aria-hidden="true"><i:chev-r/></span>
							<span class={format!("gh-tone {}", step.tone)}><i:{step.icon}/></span>
							<span class="nm">{step.name.clone()}</span>
							<span class="ghr-dur gh-num">{step.took.clone()}</span>
						</button>
						if let Some(body) = step.body {
							{|doc, parent| log::body(doc, parent, body, Rc::clone(&retry))}
						}
					</div>
				}
			</div>
		</div>
	)
}

/// Opens (`open`) or folds step `step` of job `job` in GitHub block `id`.
fn open_step(app: &mut Tern, id: u64, job: u64, step: u32, open: bool) {
	if let Some(state) = state(app, id) {
		state.steps.insert((job, step), open);
		state.rev += 1;
	}
	app.render();
}

/// Opens or folds the group at line `line` of job `job`'s log part `part`
/// in GitHub block `id`.
fn fold_group(app: &mut Tern, id: u64, job: u64, part: usize, line: u32) {
	if let Some(state) = state(app, id) {
		let open = state.groups.entry((job, part)).or_default();
		if let Some(at) = open.iter().position(|&l| l == line) {
			open.swap_remove(at);
		} else {
			open.push(line);
		}
		state.rev += 1;
	}
	app.render();
}

/// Shows or hides the log's timestamps in GitHub block `id`.
fn toggle_stamps(app: &mut Tern, id: u64) {
	if let Some(state) = state(app, id) {
		state.stamps = !state.stamps;
	}
	app.render();
}

/// Whether the job view's find shows in GitHub block `id`.
pub(super) fn finding(app: &Tern, id: u64) -> bool {
	app.stage
		.registered::<super::GitHubView>(id)
		.is_some_and(|v| v.run.find.open)
}

/// Opens the job view's find in GitHub block `id` (focused), or closes it.
pub(super) fn toggle_find(app: &mut Tern, id: u64) {
	if let Some(state) = state(app, id) {
		let open = !state.find.open;
		state.find.open = open;
		state.find.focus = open;
		if !open {
			state.find.query.clear();
			state.find.hits.clear();
		}
		state.rev += 1;
	}
	app.render();
}

/// Opens the find and focuses it (⌘F).
pub(super) fn open_find(app: &mut Tern, id: u64) {
	if let Some(state) = state(app, id) {
		state.find.open = true;
		state.find.focus = true;
	}
	app.render();
}

/// Looks for `query` in the shown job's log in GitHub block `id`: every
/// line holding it, the find at the first.
fn find(app: &mut Tern, id: u64, query: &str) {
	let Some(state) = state(app, id) else {
		return;
	};
	query.clone_into(&mut state.find.query);
	state.find.hits.clear();
	state.find.at = 0;
	let needle = query.to_lowercase();
	if let Some((_, text)) = &state.text
		&& !needle.is_empty()
	{
		for (part, lines) in text.parts.iter().enumerate() {
			for (line, shape) in lines.iter().enumerate() {
				if shape.kind != log::Kind::End && log::contains(text.text(part, line), &needle) {
					state
						.find
						.hits
						.push((part, u32::try_from(line).unwrap_or_default()));
				}
			}
		}
	}
	state.rev += 1;
	show_hit(state);
	app.render();
}

/// Moves the find to the next hit (`forward`) or the one before.
fn step_find(app: &mut Tern, id: u64, forward: bool) {
	let Some(state) = state(app, id) else {
		return;
	};
	let n = state.find.hits.len();
	if n == 0 {
		return;
	}
	state.find.at = if forward {
		(state.find.at + 1) % n
	} else {
		(state.find.at + n - 1) % n
	};
	state.rev += 1;
	show_hit(state);
	app.render();
}

/// Marks the find's hit to scroll to on the next draw (its step and group
/// open while the find is at it).
fn show_hit(state: &mut State) {
	let Some(&(part, line)) = state.find.hits.get(state.find.at) else {
		return;
	};
	aim(state, part, line);
}

/// Marks line `line` of the shown job's log part `part` to scroll to on
/// the next draw.
const fn aim(state: &mut State, part: usize, line: u32) {
	state.reveal = Some((part, line));
}

/// After a draw of GitHub block `id`'s page in `host`: scrolls to the line
/// asked for and focuses the find's field when asked.
fn reveal_and_focus(app: &mut Tern, id: u64, host: NodeId) {
	let Some(state) = state(app, id) else {
		return;
	};
	let focus = std::mem::take(&mut state.find.focus);
	let reveal = state.reveal_at.take();
	if focus
		&& let Some(input) = app
			.ui
			.query_all_in(host, ".ghr-find input")
			.ok()
			.and_then(|v| v.first().copied())
	{
		app.ui.focus(input);
	}
	if let Some((part, index)) = reveal
		&& let Some(list) = app
			.ui
			.query_all_in(host, &format!(".ghr-log[data-part=\"{part}\"] .ghr-lines"))
			.ok()
			.and_then(|v| v.first().copied())
	{
		app.ui.reveal_item(list, index, ScrollBlock::Center);
	}
}

/// Wires ⌘F of GitHub block `id` (whose page is drawn in `host`) to the
/// job view's find, once.
fn wire_keys(app: &mut Tern, id: u64, host: NodeId) {
	let Some(root) = app.ui.closest(host, ".gh") else {
		return;
	};
	let Some(state) = state(app, id) else {
		return;
	};
	if std::mem::replace(&mut state.keys, true) {
		return;
	}
	app.ui.on(root, EventKind::KeyDown, move |doc, ev| {
		let mods = ev.mods;
		if ev.key != Some(Key::Char('f')) || !mods.primary || mods.shift || mods.alt {
			return;
		}
		if doc
			.query_all_in(root, ".ghr.on-job")
			.map_or(true, |v| v.is_empty())
		{
			return;
		}
		ev.prevent();
		ev.stop();
		crate::view::defer(doc, move |app| open_find(app, id));
	});
}

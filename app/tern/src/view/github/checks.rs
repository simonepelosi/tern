//! A pull request's Checks tab: how the checks on its head commit came out
//! (a summary of the tally), then each workflow's checks and the commit
//! statuses, failing first, each with its outcome, how long it ran and a
//! Details link (an Actions job's opens its run in the block).

use std::borrow::Cow;

use stencil_i18n::tr;
use stencil_ui::{Document, Event, NodeId, ui};
use tern_icons::Icon;

use super::{Tern, parts};
use crate::github::{
	Query, Repo,
	model::{self, Check, Outcome, Tally},
};

/// What a check's group is.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
	/// An Actions workflow's (or another app's named suite's) jobs.
	Workflow(String),
	/// Check runs without a workflow.
	Other,
	/// Commit statuses.
	Statuses,
}

/// A group of checks as the tab lists it.
struct Group<'a> {
	/// What it is.
	kind:   Kind,
	/// Its checks, in GitHub's order.
	checks: Vec<&'a Check>,
}

/// Where an outcome sorts: failing first, then still running, then the
/// rest (GitHub's order).
const fn rank(outcome: Outcome) -> u8 {
	match outcome {
		Outcome::Failure | Outcome::Cancelled | Outcome::ActionRequired => 0,
		Outcome::Pending => 1,
		Outcome::Success | Outcome::Skipped | Outcome::Neutral => 2,
	}
}

/// `checks` by workflow (commit statuses their own group, check runs
/// without one in Other checks), each group's checks and the groups failing
/// first, then pending, then the rest; ties keep GitHub's order.
fn groups(checks: &[Check]) -> Vec<Group<'_>> {
	let mut out: Vec<Group<'_>> = Vec::new();
	for check in checks {
		let kind = if check.kind == "StatusContext" {
			Kind::Statuses
		} else if check.workflow_name.is_empty() {
			Kind::Other
		} else {
			Kind::Workflow(check.workflow_name.clone())
		};
		match out.iter_mut().find(|g| g.kind == kind) {
			Some(group) => group.checks.push(check),
			None => out.push(Group { kind, checks: vec![check] }),
		}
	}
	for group in &mut out {
		group.checks.sort_by_key(|c| rank(c.outcome()));
	}
	let worst = |g: &Group<'_>| g.checks.first().map_or(u8::MAX, |c| rank(c.outcome()));
	out.sort_by(|a, b| {
		let tail = |k: &Kind| !matches!(k, Kind::Workflow(_));
		worst(a)
			.cmp(&worst(b))
			.then(tail(&a.kind).cmp(&tail(&b.kind)))
	});
	out
}

/// A check as its row shows it.
struct Row {
	/// Its outcome's glyph.
	icon:    Icon,
	/// Its tone class.
	tone:    &'static str,
	/// Its name (a job's, or a status's context).
	name:    String,
	/// Its full label (`Workflow / job` or context), for agent prompts.
	label:   String,
	/// `Failed · 11m 25s`.
	meta:    String,
	/// A status's description.
	desc:    String,
	/// Its page; with its name, its key (a workflow can list a job once per
	/// run, each run's job its own page).
	link:    Option<String>,
	/// Whether it failed, was cancelled, or needs approval.
	failing: bool,
}

/// A group as the tab draws it.
struct Shown {
	/// Its title.
	title: String,
	/// Its icon.
	icon:  Icon,
	/// Its checks.
	rows:  Vec<Row>,
}

/// Check `check`'s row.
fn row(check: &Check) -> Row {
	let outcome = check.outcome();
	let (icon, tone) = parts::outcome_glyph(outcome);
	let word = parts::outcome_word(outcome);
	let took = match outcome {
		Outcome::Skipped | Outcome::Neutral => None,
		// A status says when it was set, not how long it ran.
		_ if check.kind == "StatusContext" => None,
		_ => parts::took(check.started_at.as_deref(), check.completed_at.as_deref()),
	};
	let name = if check.kind == "StatusContext" {
		check.context.clone()
	} else {
		check.name.clone()
	};
	Row {
		icon,
		tone,
		name,
		label: check.label(),
		meta: took.map_or_else(|| word.clone().into_owned(), |t| format!("{word} · {t}")),
		desc: check.description.clone().unwrap_or_default(),
		link: check.link().map(str::to_owned),
		failing: super::is_failing_check(check),
	}
}

/// What the summary says of `tally`: its title and its counts
/// (`3 successful, 1 failing, 1 skipped`).
fn summary(tally: Tally) -> (Cow<'static, str>, String) {
	let title = match tally.outcome() {
		Some(Outcome::Failure) => tr!("github_tabs.checks.some_failed"),
		Some(Outcome::Pending) => tr!("github_tabs.checks.some_pending"),
		_ => tr!("github_tabs.checks.all_passed"),
	};
	let mut words = Vec::new();
	if tally.success > 0 {
		words.push(tr!("github_tabs.checks.n_success", count = tally.success));
	}
	if tally.failure > 0 {
		words.push(tr!("github_tabs.checks.n_failure", count = tally.failure));
	}
	if tally.pending > 0 {
		words.push(tr!("github_tabs.checks.n_pending", count = tally.pending));
	}
	if tally.skipped > 0 {
		words.push(tr!("github_tabs.checks.n_skipped", count = tally.skipped));
	}
	(title, words.join(", "))
}

/// Draws pull request `pull`'s Checks tab into `host` for GitHub block
/// `id` (the pull request page calls it for its Checks tab). While any
/// check runs, the pull request is asked again every
/// [`super::FRESH_LIVE`].
pub(super) fn sync(app: &mut Tern, id: u64, host: NodeId, repo: &Repo, pull: &model::Pull) {
	let checks = &pull.status_check_rollup;
	let tally = Tally::of(checks);
	if tally.pending > 0 {
		let now = app.ui.now;
		app.github
			.want(&Query::Pull(repo.clone(), pull.number), now, super::FRESH_LIVE);
		super::again_in(app, id, super::FRESH_LIVE);
	}
	let (sum_icon, sum_tone) = parts::outcome_glyph(tally.outcome().unwrap_or(Outcome::Success));
	let (title, counts) = summary(tally);
	let shown: Vec<Shown> = groups(checks)
		.into_iter()
		.map(|g| {
			let (title, icon) = match g.kind {
				Kind::Workflow(name) => (name, Icon::Workflow),
				Kind::Other => (tr!("github_tabs.checks.other").into_owned(), Icon::Workflow),
				Kind::Statuses => (tr!("github_tabs.checks.statuses").into_owned(), Icon::Commit),
			};
			Shown { title, icon, rows: g.checks.into_iter().map(row).collect() }
		})
		.collect();
	let empty = checks.is_empty();
	let number = pull.number;
	let sha: String = pull.head_ref_oid.chars().take(7).collect();
	ui!(retain &mut app.ui, host =>
		<div class="ghk">
			<div class="ght-empty" class:gone={!empty}>
				<span class="ght-empty-ico" aria-hidden="true"><i:workflow/></span>
				<span>{tr!("github_tabs.checks.none")}</span>
			</div>
			<div class="ghk-sum" class:gone={empty}>
				<span class={format!("gh-tone {sum_tone}")} aria-hidden="true"><i:{sum_icon}/></span>
				<div class="ghk-sum-text">
					<div class="ghk-sum-t">{title.into_owned()}</div>
					<div class="ghk-sum-s">
						<span class="gh-num">{counts}</span>
						<span class="ghk-on">{tr!("github_tabs.checks.on_commit")}</span>
						<span class="gh-sha">{sha}</span>
					</div>
				</div>
			</div>
			for group in shown, key = group.title.clone() {
				<section class="ghk-grp">
					<h3 class="ghk-grp-h">
						<span class="ghk-grp-ico" aria-hidden="true"><i:{group.icon}/></span>
						<span class="ghk-grp-t">{group.title}</span>
						<span class="ghk-grp-n gh-num">{group.rows.len().to_string()}</span>
					</h3>
					<ul class="ghk-list">
						for row in group.rows, key = (row.name.clone(), row.link.clone()) {
							<li class="ghk-row">
								<span class={format!("gh-tone {}", row.tone)} aria-hidden="true"><i:{row.icon}/></span>
								<div class="ghk-main">
									<span class="ghk-name">{row.name}</span>
									<span class="ghk-meta gh-num">{row.meta}</span>
									<span class="ghk-desc" class:gone={row.desc.is_empty()}>{row.desc}</span>
								</div>
								if row.failing {
									<button class="btn sm quiet ghk-details" type="button"
										on:click={{
											let repo = repo.clone();
											let label = row.label.clone();
											let link = row.link.clone();
											move |doc: &mut Document, _: &mut Event| {
												let repo = repo.clone();
												let label = label.clone();
												let link = link.clone();
												crate::view::defer(doc, move |app| {
													super::ask_agent_about_check(
														app,
														id,
														&repo,
														number,
														&label,
														link.as_deref(),
													);
												});
											}
										}}>
										<i:sparkle/>
										<span>{tr!("github.agent.ask_check")}</span>
									</button>
								}
								<button class="btn sm quiet ghk-details" class:gone={row.link.is_none()}
									type="button" data-href={row.link.unwrap_or_default()}>
									{tr!("github_tabs.checks.details")}</button>
							</li>
						}
					</ul>
				</section>
			}
		</div>
	);
}

#[cfg(test)]
mod tests {
	use super::{Kind, groups};
	use crate::github::model::Check;

	fn run(workflow: &str, name: &str, conclusion: &str) -> Check {
		Check {
			kind: "CheckRun".into(),
			name: name.into(),
			workflow_name: workflow.into(),
			status: if conclusion.is_empty() {
				"IN_PROGRESS"
			} else {
				"COMPLETED"
			}
			.into(),
			conclusion: conclusion.into(),
			..Check::default()
		}
	}

	#[test]
	fn failing_checks_and_their_workflows_come_first() {
		let status = Check {
			kind: "StatusContext".into(),
			context: "ci/robo".into(),
			state: "SUCCESS".into(),
			..Check::default()
		};
		let checks = [
			run("", "Proof", "SKIPPED"),
			run("Docs", "build", "SUCCESS"),
			status,
			run("CI", "build", "SUCCESS"),
			run("CI", "lint", ""),
			run("CI", "test", "FAILURE"),
		];
		let shape: Vec<(Kind, String)> = groups(&checks)
			.into_iter()
			.map(|g| {
				(
					g.kind,
					g.checks
						.iter()
						.map(|c| c.label())
						.collect::<Vec<_>>()
						.join(", "),
				)
			})
			.collect();
		assert_eq!(shape, [
			(Kind::Workflow("CI".into()), "CI / test, CI / lint, CI / build".to_owned()),
			(Kind::Workflow("Docs".into()), "Docs / build".to_owned()),
			(Kind::Other, "Proof".to_owned()),
			(Kind::Statuses, "ci/robo".to_owned()),
		]);
	}
}

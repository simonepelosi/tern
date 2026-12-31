//! A pull request's page: its header (title, state, who merges what into
//! what), its tabs (Conversation · Commits · Checks · Files changed), and
//! on the Conversation tab the conversation ([`super::timeline`]) beside the
//! metadata rail ([`super::rail`]), then the merge box (checks, review,
//! mergeability, auto-merge, and Merge ⌄ for those who may) and the
//! composer ([`super::compose`]). The other tabs draw themselves
//! ([`super::commits`], [`super::checks`], [`super::files`]).
//!
//! While checks run on an open pull request, the page asks again every
//! [`super::FRESH_LIVE`].

use std::{borrow::Cow, sync::Arc};

use stencil_i18n::tr;
use stencil_kit::MenuItem;
use stencil_ui::{Document, Event as UiEvent, NodeId, ui};
use tern_icons::Icon;

use super::{GitHubView, Tern, compose, more, parts, rail, timeline};
use crate::github::{
	Act, Answer, Data, PullTab, Query, Repo, Target,
	model::{Outcome, Pull, PullStatus, RepoInfo, Tally},
	query::MergeMethod,
};

/// The page's own state.
#[derive(Default)]
pub(super) struct State {
	/// Comment drafts by number.
	drafts: compose::Drafts,
	/// The merge method picked in Merge ⌄ (else the repository's first).
	method: Option<MergeMethod>,
	/// Delete branch after merge, as toggled in Merge ⌄ (else the
	/// repository's setting).
	delete: Option<bool>,
	/// The last rendered pull request tab, so switching tabs closes any hover
	/// popover anchored inside the hidden tab.
	tab:    Option<PullTab>,
}

/// Where the page keeps its drafts.
const fn drafts(view: &mut GitHubView) -> &mut compose::Drafts {
	&mut view.pull.drafts
}

/// Draws pull request `target` into `host` for GitHub block `id`.
pub(super) fn sync(app: &mut Tern, id: u64, host: NodeId, target: &Target) {
	let Target::Pull { repo, number, tab } = target else {
		return;
	};
	let (number, tab) = (*number, *tab);
	let q = Query::Pull(repo.clone(), number);
	let Some(data) = app.github.slot(&q).and_then(|s| s.data.clone()) else {
		return;
	};
	let Some(pull) = Pull::of(&data) else {
		return;
	};
	let info_data: Option<Arc<Data>> = app
		.github
		.slot(&Query::Repo(repo.clone()))
		.and_then(|s| s.data.clone());
	let info = info_data.as_deref().and_then(RepoInfo::of);
	let status = pull.status();
	let tally = Tally::of(&pull.status_check_rollup);
	if matches!(status, PullStatus::Open | PullStatus::Draft) && tally.pending > 0 {
		app.github.want(&q, app.ui.now, super::FRESH_LIVE);
		super::again_in(app, id, super::FRESH_LIVE);
	}
	let (glyph, tone) = parts::pull_glyph(status);
	let author = pull
		.author
		.as_ref()
		.map_or("ghost", |a| a.shown())
		.to_owned();
	let conversation = pull.comments.len()
		+ pull
			.reviews
			.iter()
			.filter(|r| !r.body.trim().is_empty() || !r.state.eq_ignore_ascii_case("COMMENTED"))
			.count();
	let tabs = [
		(PullTab::Conversation, Icon::Message, tr!("github_pull.tab.conversation"), conversation),
		(PullTab::Commits, Icon::Commit, tr!("github_pull.tab.commits"), pull.commits.len()),
		(PullTab::Checks, Icon::IssueClosed, tr!("github_pull.tab.checks"), tally.total() as usize),
		(PullTab::Files, Icon::Diff, tr!("github_pull.tab.files"), pull.changed_files as usize),
	];
	let check_glyph = tally.outcome().map(parts::outcome_glyph);
	let commits = pull.commits.len();
	let by = match status {
		PullStatus::Merged => pull
			.merged_by
			.as_ref()
			.map_or_else(|| author.clone(), |a| a.shown().to_owned()),
		_ => author.clone(),
	};
	let verb = if status == PullStatus::Merged {
		tr!("github_pull.meta.merged", count = commits)
	} else {
		tr!("github_pull.meta.wants_to_merge", count = commits)
	};
	let when = match status {
		PullStatus::Merged => pull.merged_at.as_deref().map(parts::ago),
		_ => None,
	};
	let mine = info.is_some_and(|i| !i.viewer.is_empty() && i.viewer == author);
	let review_threads = app
		.github
		.get::<Vec<crate::github::model::ReviewComment>>(&Query::ReviewComments(repo.clone(), number))
		.map_or(0, |comments| super::current_thread_count(comments));
	let tools = more::Tools {
		repo: repo.clone(),
		number,
		pull: true,
		title: pull.title.clone(),
		url: Target::Pull { repo: repo.clone(), number, tab: PullTab::Conversation }.url(),
		edit: mine || info.is_some_and(RepoInfo::can_triage),
		draftable: status == PullStatus::Open && (mine || info.is_some_and(RepoInfo::can_write)),
	};
	let (mut rail_host, mut tl_host, mut merge_host, mut cmp_host) = (None, None, None, None);
	let (mut commits_host, mut checks_host, mut files_host, mut tools_host) =
		(None, None, None, None);
	let (mut scroll_el, mut bar_host) = (NodeId::default(), NodeId::default());
	ui!(retain &mut app.ui, host =>
		<div class="gh-pv">
			<header class="gh-pv-head">
				<div class="gh-pv-top">
					<h1 class="gh-pv-title">
						<span class="gh-pv-tt">{pull.title.clone()}</span>
						<span class="gh-pv-num">{format!("#{number}")}</span>
					</h1>
					<div class="gh-pv-host" ref={&mut tools_host}/>
				</div>
				<div class="gh-pv-meta">
					<span class={format!("gh-badge {tone}")}><i:{glyph}/><span>{parts::pull_word(status)}</span></span>
					<span class="gh-pv-by">
						<span class="gh-pv-who">{by}</span>
						<span>{verb}</span>
						<span class="gh-br" title={pull.base_ref_name.clone()}>{pull.base_ref_name.clone()}</span>
						<span>{tr!("github_pull.meta.from")}</span>
						<span class="gh-br" title={pull.head_label()}>{pull.head_label()}</span>
						if let Some(when) = &when {
							<span class="gh-pv-when" title={parts::date(pull.merged_at.as_deref().unwrap_or_default())}>{when.clone()}</span>
						}
					</span>
					if review_threads > 0 {
						<button class="btn sm quiet" type="button"
							on:click={{
								let repo = repo.clone();
								move |doc: &mut Document, _: &mut UiEvent| {
									let repo = repo.clone();
									crate::view::defer(doc, move |app| {
										super::send_threads_to_agent(app, id, &repo, number);
									});
								}
							}}>
							<i:sparkle/>
							<span>{tr!("github.agent.send_threads", count = review_threads)}</span>
						</button>
					}
				</div>
				<nav class="gh-pv-tabs" role="tablist" aria-label={tr!("github_pull.tab.about")}>
					for (t, icon, label, count) in &tabs, key = format!("{t:?}") {
						<button class="gh-pv-tab" class:on={*t == tab} type="button" role="tab"
							aria-selected={if *t == tab { "true" } else { "false" }}
							data-href={Target::Pull { repo: repo.clone(), number, tab: *t }.url()}>
							<i:{*icon}/>
							<span class="gh-pv-tab-l">{label.clone()}</span>
							if let Some((ci, ct)) = check_glyph.filter(|_| *t == PullTab::Checks) {
								<span class={format!("gh-tone gh-pv-tab-tone {ct}")}><i:{ci}/></span>
							}
							<span class="gh-pv-count gh-num">{*count}</span>
							if *t == PullTab::Files {
								<span class="gh-pv-delta gh-num">
									<span class="add">{format!("+{}", pull.additions)}</span>
									<span class="del">{format!("−{}", pull.deletions)}</span>
								</span>
							}
						</button>
					}
				</nav>
			</header>
			<div ref={&mut scroll_el} class="gh-pv-scroll"
				on:scroll={|doc: &mut Document, ev: &mut UiEvent| {
					let scroller = ev.current;
					crate::view::defer_tracked(doc, move |app| {
						crate::view::git::peek::close_if_detached_or_under(app, Some(scroller));
					});
				}}>
				<div class="gh-pv-convo" class:gone={tab != PullTab::Conversation}>
					<div class="gh-pv-main">
						<div class="gh-pv-host" ref={&mut tl_host}/>
						<div class="gh-pv-host" ref={&mut merge_host}/>
						<div class="gh-pv-host" ref={&mut cmp_host}/>
					</div>
					<div class="gh-pv-side" ref={&mut rail_host}/>
				</div>
				<div class="gh-pv-tab-host" class:gone={tab != PullTab::Commits} ref={&mut commits_host}/>
				<div class="gh-pv-tab-host" class:gone={tab != PullTab::Checks} ref={&mut checks_host}/>
				<div class="gh-pv-tab-host" class:gone={tab != PullTab::Files} ref={&mut files_host}/>
			</div>
			<div ref={&mut bar_host} class="kit-bar-host"/>
		</div>
	);
	let _ = stencil_kit::Scrollbar::attach(&mut app.ui, bar_host, scroll_el);
	if let Some(tools_host) = tools_host {
		more::sync(app, id, tools_host, &tools);
	}
	match tab {
		PullTab::Conversation => {
			if let Some(rail_host) = rail_host {
				rail::sync(app, id, rail_host, &rail::Facts {
					repo,
					number,
					pull: true,
					reviews: &pull.latest_reviews,
					requests: &pull.review_requests,
					assignees: &pull.assignees,
					labels: &pull.labels,
					milestone: pull.milestone.as_ref(),
					projects: &pull.project_items,
					development: &pull.closing_issues_references,
				});
			}
			if let Some(tl_host) = tl_host {
				timeline::sync(app, id, tl_host, &timeline::Conversation {
					repo,
					number,
					pull: true,
					opening: timeline::Opening {
						author:      &author,
						association: "",
						at:          &pull.created_at,
						body:        &pull.body,
						reactions:   crate::github::model::reactions(&pull.reaction_groups),
						url:         &pull.url,
					},
					comments: &pull.comments,
					reviews: &pull.reviews,
					commits: &pull.commits,
					base: &pull.base_ref_name,
					head: &pull.head_ref_name,
				});
			}
			if let Some(merge_host) = merge_host {
				merge_box(app, id, merge_host, repo, pull, info, tally);
			}
			if let Some(cmp_host) = cmp_host {
				let viewer = info.map_or("", |i| i.viewer.as_str());
				compose::sync(
					app,
					id,
					cmp_host,
					&compose::Composer {
						repo,
						number,
						pull: true,
						open: matches!(status, PullStatus::Open | PullStatus::Draft),
						triage: info.is_some_and(RepoInfo::can_triage),
						review: info.is_some_and(|i| !i.viewer.is_empty() && i.viewer != author),
						viewer,
					},
					drafts,
				);
			}
		},
		PullTab::Commits => {
			if let Some(h) = commits_host {
				super::commits::sync(app, id, h, repo, pull);
			}
		},
		PullTab::Checks => {
			if let Some(h) = checks_host {
				super::checks::sync(app, id, h, repo, pull);
			}
		},
		PullTab::Files => {
			if let Some(h) = files_host {
				super::files::sync(app, id, h, repo, pull);
			}
		},
	}
	let tab_changed = app
		.stage
		.registered_mut::<GitHubView>(id)
		.is_some_and(|v| v.pull.tab.replace(tab) != Some(tab));
	crate::view::git::peek::close_if_detached_or_under(app, tab_changed.then_some(host));
}

/// One row of the merge box: a tone glyph, a title and a dim detail.
struct Fact {
	/// The glyph and its tone class.
	glyph:          (Icon, &'static str),
	/// What it says.
	title:          Cow<'static, str>,
	/// More of it.
	detail:         String,
	/// Where it leads (the Checks tab).
	href:           Option<String>,
	/// Failing checks on this row, when an agent ask action is offered.
	failing_checks: u32,
}

/// The merge methods `info` allows, in GitHub's order of preference.
fn methods(info: Option<&RepoInfo>) -> Vec<MergeMethod> {
	let Some(info) = info else {
		return vec![MergeMethod::Squash];
	};
	let mut out = Vec::new();
	if info.squash {
		out.push(MergeMethod::Squash);
	}
	if info.rebase {
		out.push(MergeMethod::Rebase);
	}
	if info.merge_commit {
		out.push(MergeMethod::Merge);
	}
	if out.is_empty() {
		out.push(MergeMethod::Merge);
	}
	out
}

/// A merge method's button words.
fn method_word(method: MergeMethod) -> Cow<'static, str> {
	match method {
		MergeMethod::Squash => tr!("github_pull.merge.squash"),
		MergeMethod::Rebase => tr!("github_pull.merge.rebase"),
		MergeMethod::Merge => tr!("github_pull.merge.merge"),
	}
}

/// The checks fact of `tally`; `None` without checks.
fn checks_fact(tally: Tally, href: String) -> Option<Fact> {
	let outcome = tally.outcome()?;
	let mut detail = Vec::new();
	for (n, key) in [
		(tally.failure, "failing"),
		(tally.pending, "pending"),
		(tally.success, "successful"),
		(tally.skipped, "skipped"),
	] {
		if n > 0 {
			detail.push(match key {
				"failing" => tr!("github_pull.merge.n_failing", count = n),
				"pending" => tr!("github_pull.merge.n_pending", count = n),
				"successful" => tr!("github_pull.merge.n_successful", count = n),
				_ => tr!("github_pull.merge.n_skipped", count = n),
			});
		}
	}
	let title = match outcome {
		Outcome::Failure => tr!("github_pull.merge.checks_failing", count = tally.failure).into(),
		Outcome::Pending => tr!("github_pull.merge.checks_pending"),
		_ => tr!("github_pull.merge.checks_passed"),
	};
	Some(Fact {
		glyph: parts::outcome_glyph(outcome),
		title,
		detail: detail.join(", "),
		href: Some(href),
		failing_checks: tally.failure,
	})
}

/// The review fact of `pull`.
fn review_fact(pull: &Pull) -> Fact {
	let approvals = pull
		.latest_reviews
		.iter()
		.filter(|r| r.state.eq_ignore_ascii_case("APPROVED"))
		.count();
	let asked: Vec<&str> = pull.review_requests.iter().map(|r| r.shown()).collect();
	let waiting =
		(!asked.is_empty()).then(|| tr!("github_pull.merge.waiting_on", who = asked.join(", ")));
	let with_waiting = |text: String| match &waiting {
		Some(w) if text.is_empty() => w.clone(),
		Some(w) => format!("{text} · {w}"),
		None => text,
	};
	match pull.review_decision.as_str() {
		"CHANGES_REQUESTED" => {
			let who = pull
				.latest_reviews
				.iter()
				.filter(|r| r.state.eq_ignore_ascii_case("CHANGES_REQUESTED"))
				.filter_map(|r| r.author.as_ref().map(|a| a.shown().to_owned()))
				.collect::<Vec<_>>()
				.join(", ");
			Fact {
				glyph:          (Icon::Diff, "bad"),
				title:          tr!("github_pull.merge.changes_requested"),
				detail:         with_waiting(tr!("github_pull.merge.requested_by", who = who)),
				href:           None,
				failing_checks: 0,
			}
		},
		"REVIEW_REQUIRED" => Fact {
			glyph:          (Icon::Eye, "ask"),
			title:          tr!("github_pull.merge.review_required"),
			detail:         with_waiting(tr!("github_pull.merge.review_required_sub").into_owned()),
			href:           None,
			failing_checks: 0,
		},
		_ if approvals > 0 => Fact {
			glyph:          (Icon::Check, "ok"),
			title:          tr!("github_pull.merge.approved"),
			detail:         with_waiting(tr!("github_pull.merge.n_approvals", count = approvals)),
			href:           None,
			failing_checks: 0,
		},
		_ => Fact {
			glyph:          (Icon::Eye, "off"),
			title:          tr!("github_pull.merge.no_reviews"),
			detail:         with_waiting(String::new()),
			href:           None,
			failing_checks: 0,
		},
	}
}

/// The mergeability fact of `pull`.
fn merge_fact(pull: &Pull) -> Fact {
	let fact = |glyph, title, detail: Cow<'static, str>| Fact {
		glyph,
		title,
		detail: detail.into_owned(),
		href: None,
		failing_checks: 0,
	};
	if pull.mergeable == "CONFLICTING" || pull.merge_state_status == "DIRTY" {
		return fact(
			(Icon::Warn, "bad"),
			tr!("github_pull.merge.conflicts"),
			tr!("github_pull.merge.conflicts_sub"),
		);
	}
	match pull.merge_state_status.as_str() {
		"BEHIND" => fact(
			(Icon::Branch, "ask"),
			tr!("github_pull.merge.behind"),
			tr!("github_pull.merge.behind_sub"),
		),
		"BLOCKED" => fact(
			(Icon::Lock, "bad"),
			tr!("github_pull.merge.blocked"),
			tr!("github_pull.merge.blocked_sub"),
		),
		"UNSTABLE" => fact(
			(Icon::Check, "ok"),
			tr!("github_pull.merge.clean"),
			tr!("github_pull.merge.unstable_sub"),
		),
		"DRAFT" => fact(
			(Icon::PullRequestDraft, "off"),
			tr!("github_pull.merge.draft"),
			tr!("github_pull.merge.draft_sub"),
		),
		"CLEAN" | "HAS_HOOKS" => fact(
			(Icon::Check, "ok"),
			tr!("github_pull.merge.clean"),
			tr!("github_pull.merge.clean_sub"),
		),
		_ => fact((Icon::CircleDashed, "run"), tr!("github_pull.merge.checking"), Cow::Borrowed("")),
	}
}

/// The merge box of `pull` into `host`: for an open pull request its
/// facts and, for those with write access, Merge ⌄ (Ready for review on
/// a draft); for a merged or closed one, how it ended.
fn merge_box(
	app: &mut Tern,
	id: u64,
	host: NodeId,
	repo: &Repo,
	pull: &Pull,
	info: Option<&RepoInfo>,
	tally: Tally,
) {
	let number = pull.number;
	let status = pull.status();
	let open = matches!(status, PullStatus::Open | PullStatus::Draft);
	let write = info.is_some_and(RepoInfo::can_write);
	let checks_href = Target::Pull { repo: repo.clone(), number, tab: PullTab::Checks }.url();
	let mut facts = Vec::new();
	if open {
		facts.push(review_fact(pull));
		facts.extend(checks_fact(tally, checks_href));
		facts.push(merge_fact(pull));
	}
	let auto = pull.auto_merge_request.as_ref().map(|a| {
		let how = match a.merge_method.as_str() {
			"SQUASH" => tr!("github_pull.merge.how_squash"),
			"REBASE" => tr!("github_pull.merge.how_rebase"),
			_ => tr!("github_pull.merge.how_merge"),
		};
		let by = a.enabled_by.as_ref().map_or("", |p| p.shown());
		tr!("github_pull.merge.auto_on", how = how.as_ref(), who = by)
	});
	let (method, delete) = choice(app, id, info);
	let mine = |a: &Act| a.repo() == repo && a.number() == Some(number);
	let merging = app
		.github
		.acting(|a| mine(a) && matches!(a, Act::Merge { .. }));
	let readying = app
		.github
		.acting(|a| mine(a) && matches!(a, Act::Draft { .. }));
	let disabling = app
		.github
		.acting(|a| mine(a) && matches!(a, Act::DisableAutoMerge { .. }));
	let conflicts = pull.mergeable == "CONFLICTING" || pull.merge_state_status == "DIRTY";
	let draft = status == PullStatus::Draft;
	let (end_glyph, end_text, end_at) = if status == PullStatus::Merged {
		let by = pull.merged_by.as_ref().map_or("", |a| a.shown());
		let at = pull.merged_at.clone().unwrap_or_default();
		(
			(Icon::Merge, "merged"),
			tr!("github_pull.merge.merged_by", who = by, when = parts::ago(&at)),
			at,
		)
	} else {
		let at = pull.closed_at.clone().unwrap_or_default();
		(
			(Icon::PullRequestClosed, "closed"),
			tr!("github_pull.merge.closed", when = parts::ago(&at)),
			at,
		)
	};
	let lead = if !open {
		end_glyph
	} else if conflicts || facts.iter().any(|f| f.glyph.1 == "bad") {
		(Icon::Merge, "bad")
	} else if facts.iter().any(|f| matches!(f.glyph.1, "ask" | "run")) {
		(Icon::Merge, "ask")
	} else {
		(Icon::Merge, "ok")
	};
	ui!(retain &mut app.ui, host =>
		<div class="gh-tl-item gh-mb-item">
			<span class="gh-tl-gut"><span class={format!("gh-tone gh-mb-lead {}", lead.1)}><i:{lead.0}/></span></span>
			if open {
				<section class="gh-mb" aria-label={tr!("github_pull.merge.about")}>
					for (i, f) in facts.iter().enumerate(), key = i {
						<div class="gh-mb-row" class:link={f.href.is_some()} data-href={f.href.clone()}>
							<span class={format!("gh-tone {}", f.glyph.1)}><i:{f.glyph.0}/></span>
							<div class="gh-mb-text">
								<div class="gh-mb-t">{f.title.clone()}</div>
								if !f.detail.is_empty() {
									<div class="gh-mb-d">{f.detail.clone()}</div>
								}
							</div>
							if f.failing_checks > 0 {
								<button class="btn sm quiet gh-mb-btn" type="button"
									on:click={{
										let repo = repo.clone();
										move |doc: &mut Document, ev: &mut UiEvent| {
											ev.stop();
											let repo = repo.clone();
											crate::view::defer(doc, move |app| {
												super::ask_agent_about_failing_checks(app, id, &repo, number);
											});
										}
									}}>
									<i:sparkle/>
									<span>{tr!("github.agent.ask_checks", count = f.failing_checks)}</span>
								</button>
							}
							if f.href.is_some() {
								<span class="gh-mb-go" aria-hidden="true"><i:chev-r/></span>
							}
						</div>
					}
					if let Some(auto) = &auto {
						<div class="gh-mb-row">
							<span class="gh-tone ok"><i:merge/></span>
							<div class="gh-mb-text"><div class="gh-mb-t">{auto.clone()}</div></div>
							if write {
								<button class="btn sm gh-mb-btn" class:busy={disabling} type="button" disabled={disabling}
									on:click={move |doc: &mut Document, _: &mut UiEvent| {
										crate::view::defer(doc, move |app| run(app, id, number, Do::DisableAuto));
									}}><span class="gh-spin"/><span class="gh-lbl">{tr!("github_pull.merge.disable_auto")}</span></button>
							}
						</div>
					}
					if write {
						<div class="gh-mb-act">
							if draft {
								<button class="btn accent gh-mb-go-btn" class:busy={readying} type="button" disabled={readying}
									on:click={move |doc: &mut Document, _: &mut UiEvent| {
										crate::view::defer(doc, move |app| run(app, id, number, Do::Ready));
									}}><span class="gh-spin"/><span class="gh-lbl">{tr!("github_pull.merge.ready")}</span></button>
							}
							if !draft {
								<div class="gh-mb-split">
									<button class="btn accent gh-mb-go-btn" class:busy={merging} type="button"
										disabled={merging || conflicts}
										on:click={move |doc: &mut Document, _: &mut UiEvent| {
											crate::view::defer(doc, move |app| run(app, id, number, Do::Merge));
										}}><span class="gh-spin"/><span class="gh-lbl">{method_word(method)}</span></button>
									<button class="btn accent gh-mb-chev" type="button" disabled={merging}
										aria-label={tr!("github_pull.merge.options")} title={tr!("github_pull.merge.options")}
										on:click={move |doc: &mut Document, ev: &mut UiEvent| {
											let anchor = ev.current;
											crate::view::defer(doc, move |app| run(app, id, number, Do::Menu(anchor)));
										}}><i:chev/></button>
								</div>
							}
							<span class="gh-mb-note" class:gone={!delete || draft}>{tr!("github_pull.merge.deletes_branch")}</span>
						</div>
					}
					if !write && info.is_some() {
						<div class="gh-mb-act"><span class="gh-mb-note">{tr!("github_pull.merge.no_write")}</span></div>
					}
				</section>
			}
			if !open {
				<div class="gh-mb-end">
					<span class="gh-mb-end-t" title={parts::date(&end_at)}>{end_text.clone()}</span>
				</div>
			}
		</div>
	);
}

/// The merge method and branch deletion GitHub block `id`'s Merge uses:
/// those picked in Merge ⌄, else the first method `info` allows and the
/// repository's own setting.
fn choice(app: &mut Tern, id: u64, info: Option<&RepoInfo>) -> (MergeMethod, bool) {
	let allowed = methods(info);
	let (picked, delete) = app
		.stage
		.registered_mut::<GitHubView>(id)
		.map_or_default(|v| (v.pull.method, v.pull.delete));
	let method = picked.filter(|m| allowed.contains(m)).unwrap_or(allowed[0]);
	(method, delete.unwrap_or_else(|| info.is_some_and(|i| i.delete_branch_on_merge)))
}

/// What a merge box control does.
#[derive(Clone, Copy)]
enum Do {
	/// Turn auto-merge off.
	DisableAuto,
	/// Mark the draft ready for review.
	Ready,
	/// Merge now.
	Merge,
	/// Open Merge ⌄ under this control.
	Menu(NodeId),
}

/// Runs merge box control `what` for pull request `number` of GitHub block
/// `id`, from what the cache and the page's state hold now.
fn run(app: &mut Tern, id: u64, number: u64, what: Do) {
	let Some(repo) = app
		.session
		.pane(id)
		.and_then(crate::session::Pane::github)
		.map(|b| b.target.repo().clone())
	else {
		return;
	};
	let info = app
		.github
		.get::<RepoInfo>(&Query::Repo(repo.clone()))
		.cloned();
	let (method, delete) = choice(app, id, info.as_ref());
	match what {
		Do::DisableAuto => super::act(app, Act::DisableAutoMerge { repo, number }),
		Do::Ready => super::act(app, Act::Draft { repo, number, draft: false }),
		Do::Merge => {
			super::act(app, Act::Merge { repo, number, method, delete_branch: delete, auto: false });
		},
		Do::Menu(anchor) => {
			let Some(pull) = app.github.get::<Pull>(&Query::Pull(repo.clone(), number)) else {
				return;
			};
			let held = matches!(pull.merge_state_status.as_str(), "BLOCKED" | "BEHIND")
				|| Tally::of(&pull.status_check_rollup).pending > 0;
			let offer_auto = held && pull.auto_merge_request.is_none();
			let allowed = methods(info.as_ref());
			merge_menu(app, id, anchor, (repo, number), &allowed, (method, delete), offer_auto);
		},
	}
}

/// Merge ⌄ under `anchor` for pull request `number` of `repo`: the
/// `allowed` methods (the `current` one checked), Enable auto-merge when
/// merging must wait (`offer_auto`), and Delete branch after merge.
fn merge_menu(
	app: &mut Tern,
	id: u64,
	anchor: NodeId,
	(repo, number): (Repo, u64),
	allowed: &[MergeMethod],
	(current, delete): (MergeMethod, bool),
	offer_auto: bool,
) {
	let mut items: Vec<MenuItem> = allowed
		.iter()
		.map(|&m| {
			MenuItem::new(method_word(m))
				.radio(m == current)
				.on_click(move |doc: &mut Document| {
					crate::view::defer(doc, move |app| {
						if let Some(v) = app.stage.registered_mut::<GitHubView>(id) {
							v.pull.method = Some(m);
						}
						app.render();
					});
				})
		})
		.collect();
	if offer_auto {
		items.push(MenuItem::separator());
		items.push(
			MenuItem::new(tr!("github_pull.merge.enable_auto"))
				.lead(Icon::Clock)
				.on_click(move |doc: &mut Document| {
					let act = Act::Merge {
						repo: repo.clone(),
						number,
						method: current,
						delete_branch: delete,
						auto: true,
					};
					crate::view::defer(doc, move |app| super::act(app, act));
				}),
		);
	}
	items.push(MenuItem::separator());
	items.push(
		MenuItem::new(tr!("github_pull.merge.delete_branch"))
			.checked(delete)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					if let Some(v) = app.stage.registered_mut::<GitHubView>(id) {
						v.pull.delete = Some(!delete);
					}
					app.render();
				});
			}),
	);
	crate::view::menus::toggle_below(app, anchor, items);
}

//! An issue's page: its header (title, state, who opened it when, how
//! many comments), its conversation ([`super::timeline`]) beside the
//! metadata rail ([`super::rail`]), and the composer
//! ([`super::compose`]: Comment, Close ⌄ as completed or not planned,
//! Reopen).

use std::sync::Arc;

use stencil_i18n::tr;
use stencil_ui::{NodeId, ui};
use tern_icons::Icon;

use super::{GitHubView, Tern, compose, more, parts, rail, timeline};
use crate::github::{
	Answer, Data, Query, Target,
	model::{Issue, IssueStatus, RepoInfo, reactions},
};

/// The page's own state.
#[derive(Default)]
pub(super) struct State {
	/// Comment drafts by number.
	drafts: compose::Drafts,
}

/// Where the page keeps its drafts.
const fn drafts(view: &mut GitHubView) -> &mut compose::Drafts {
	&mut view.issue.drafts
}

/// Draws issue `target` into `host` for GitHub block `id`.
pub(super) fn sync(app: &mut Tern, id: u64, host: NodeId, target: &Target) {
	let Target::Issue { repo, number } = target else {
		return;
	};
	let number = *number;
	let Some(data) = app
		.github
		.slot(&Query::Issue(repo.clone(), number))
		.and_then(|s| s.data.clone())
	else {
		return;
	};
	let Some(issue) = Issue::of(&data) else {
		return;
	};
	let info_data: Option<Arc<Data>> = app
		.github
		.slot(&Query::Repo(repo.clone()))
		.and_then(|s| s.data.clone());
	let info = info_data.as_deref().and_then(RepoInfo::of);
	let status = issue.status();
	let (glyph, tone) = parts::issue_glyph(status);
	let author = issue
		.author
		.as_ref()
		.map_or("ghost", |a| a.shown())
		.to_owned();
	let (verb, at) = match (status, issue.closed_at.as_deref()) {
		(IssueStatus::Open, _) | (_, None) => (
			tr!("github_pull.meta.opened", when = parts::ago(&issue.created_at)),
			issue.created_at.as_str(),
		),
		(_, Some(closed)) => (tr!("github_pull.meta.closed", when = parts::ago(closed)), closed),
	};
	let comments = tr!("github_pull.meta.comments", count = issue.comments.len());
	let tools = more::Tools {
		repo: repo.clone(),
		number,
		pull: false,
		title: issue.title.clone(),
		url: target.url(),
		edit: info
			.is_some_and(|i| RepoInfo::can_triage(i) || (!i.viewer.is_empty() && i.viewer == author)),
		draftable: false,
	};
	let (mut rail_host, mut tl_host, mut cmp_host, mut tools_host) = (None, None, None, None);
	let (mut scroll_el, mut bar_host) = (NodeId::default(), NodeId::default());
	ui!(retain &mut app.ui, host =>
		<div class="gh-pv">
			<header class="gh-pv-head flat">
				<div class="gh-pv-top">
					<h1 class="gh-pv-title">
						<span class="gh-pv-tt">{issue.title.clone()}</span>
						<span class="gh-pv-num">{format!("#{number}")}</span>
					</h1>
					<div class="gh-pv-host" ref={&mut tools_host}/>
				</div>
				<div class="gh-pv-meta">
					<span class={format!("gh-badge {tone}")}><i:{glyph}/><span>{parts::issue_word(status)}</span></span>
					<span class="gh-pv-by">
						<span class="gh-pv-who">{author.clone()}</span>
						<span title={parts::date(at)}>{verb}</span>
						<span class="gh-pv-dot" aria-hidden="true">"·"</span>
						<span>{comments}</span>
					</span>
				</div>
			</header>
			<div ref={&mut scroll_el} class="gh-pv-scroll">
				<div class="gh-pv-convo">
					<div class="gh-pv-main">
						<div class="gh-pv-host" ref={&mut tl_host}/>
						<div class="gh-pv-host" ref={&mut cmp_host}/>
					</div>
					<div class="gh-pv-side" ref={&mut rail_host}/>
				</div>
			</div>
			<div ref={&mut bar_host} class="kit-bar-host"/>
		</div>
	);
	let _ = stencil_kit::Scrollbar::attach(&mut app.ui, bar_host, scroll_el);
	if let Some(tools_host) = tools_host {
		more::sync(app, id, tools_host, &tools);
	}
	if let Some(rail_host) = rail_host {
		rail::sync(app, id, rail_host, &rail::Facts {
			repo,
			number,
			pull: false,
			reviews: &[],
			requests: &[],
			assignees: &issue.assignees,
			labels: &issue.labels,
			milestone: issue.milestone.as_ref(),
			projects: &issue.project_items,
			development: &issue.closed_by_pull_requests_references,
		});
	}
	if let Some(tl_host) = tl_host {
		timeline::sync(app, id, tl_host, &timeline::Conversation {
			repo,
			number,
			pull: false,
			opening: timeline::Opening {
				author:      &author,
				association: "",
				at:          &issue.created_at,
				body:        &issue.body,
				reactions:   reactions(&issue.reaction_groups),
				url:         &issue.url,
			},
			comments: &issue.comments,
			reviews: &[],
			commits: &[],
			base: "",
			head: "",
		});
	}
	if let Some(cmp_host) = cmp_host {
		compose::sync(
			app,
			id,
			cmp_host,
			&compose::Composer {
				repo,
				number,
				pull: false,
				open: status == IssueStatus::Open,
				triage: info.is_some_and(RepoInfo::can_triage),
				review: false,
				viewer: info.map_or("", |i| i.viewer.as_str()),
			},
			drafts,
		);
	}
}

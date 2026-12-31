//! A GitHub block's toolbar: Back and Forward, where the page is
//! (`owner/name › Pull requests › #91`: the repository opens its pull
//! requests, the section switches lists), Reload, Open on GitHub and
//! Close block.

use stencil_i18n::tr;
use stencil_kit::MenuItem;
use stencil_ui::{Document, Event, NodeId, RetainedComponent, Tag, ui};
use tern_icons::Icon;

use super::Tern;
use crate::{
	github::{Page, Repo, RunFilter, State, Target},
	session::GitHubBlock,
	view::{commands::Command, stage},
};

/// What the toolbar shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Bar {
	/// Back and Forward have somewhere to go.
	history:  (bool, bool),
	/// The repository.
	repo:     String,
	/// Its pull requests' page.
	repo_url: String,
	/// The section's word (`Pull requests`).
	section:  String,
	/// The page's own crumb (`#91`; a run's `Run 1234`), empty on lists.
	leaf:     String,
	/// Something of the page is being asked.
	busy:     bool,
	/// The page's address, the ↗ button's tooltip.
	url:      String,
}

/// What the toolbar's controls ask for.
#[derive(Clone)]
enum BarAction {
	Back,
	Forward,
	Sections(NodeId),
	Reload,
	External,
}

/// The toolbar of a GitHub block. Its close button belongs to the pane,
/// independent of the page the rest of the toolbar follows.
struct Toolbar {
	bar:   Bar,
	close: NodeId,
}

impl RetainedComponent for Toolbar {
	type Action = BarAction;
	type Props<'a> = (u64, Bar);
	type State = Self;

	fn mount(doc: &mut Document, parent: NodeId, (id, bar): (u64, Bar)) -> (NodeId, Self) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		stencil_kit::Toolbar::attach(doc, root);
		let close = ui!(retain doc, root =>
			<button class="icon-btn gh-tb-b" type="button"
				aria-label={tr!("stage.stage.close_block")} title={Command::ClosePane.title()}><i:x/></button>
		);
		stage::closes(doc, close, id);
		(root, Self { bar, close })
	}

	fn patch(_: &mut Document, _: NodeId, state: &mut Self, (_, bar): (u64, Bar)) {
		state.bar = bar;
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut Self) {
		let bar = &state.bar;
		let back = super::super::git::spelled(&tr!("github.head.back"), "cmd+[");
		let forward = super::super::git::spelled(&tr!("github.head.forward"), "cmd+]");
		let reload = super::super::git::spelled(&tr!("github.head.reload"), "cmd+r");
		let (owner, name) = bar.repo.split_once('/').unwrap_or(("", &bar.repo));
		ui!(patch doc, root =>
			<div class="gh-tb">
				<button class="icon-btn gh-tb-b" type="button" disabled={!bar.history.0}
					aria-label={tr!("github.head.back")} title={back}
					on:click={BarAction::Back}><i:back/></button>
				<button class="icon-btn gh-tb-b" type="button" disabled={!bar.history.1}
					aria-label={tr!("github.head.forward")} title={forward}
					on:click={BarAction::Forward}><i:chev-r/></button>
				<nav class="gh-crumbs" aria-label={tr!("github.head.where")}>
					<button class="gh-crumb gh-repo" type="button" data-href={bar.repo_url.clone()}>
						<span class="dim">{format!("{owner}/")}</span>
						<span class="nm">{name.to_owned()}</span>
					</button>
					<span class="gh-sep" aria-hidden="true">"›"</span>
					<button class="gh-crumb gh-sect" type="button" aria-haspopup="menu"
						title={tr!("github.head.switch")}
						on:click={|doc: &mut Document, ev: &mut Event| {
							doc.emit(ev.current, BarAction::Sections(ev.current));
						}}>
						<span class="nm">{bar.section.clone()}</span><i:chev/>
					</button>
					<span class="gh-sep" class:gone={bar.leaf.is_empty()} aria-hidden="true">"›"</span>
					<span class="gh-crumb gh-leaf" class:gone={bar.leaf.is_empty()}
						aria-current="page">{bar.leaf.clone()}</span>
				</nav>
				<span class="gh-tb-sp"/>
				<button class="icon-btn gh-tb-b" class:busy={bar.busy} type="button"
					aria-label={tr!("github.head.reload")} title={reload}
					on:click={BarAction::Reload}><i:refresh/></button>
				<button class="icon-btn gh-tb-b gh-ext" type="button"
					aria-label={tr!("github.head.open_on_github")}
					title={format!("{}\n{}", tr!("github.head.open_on_github"), bar.url)}
					on:click={BarAction::External}><i:open/></button>
				{state.close}
			</div>
		);
	}
}

/// Draws GitHub block `id`'s toolbar for `block` into `host`.
pub(super) fn sync(app: &mut Tern, id: u64, host: NodeId, block: &GitHubBlock) {
	let target = &block.target;
	let repo = target.repo();
	let section = match target.page() {
		Page::Pulls | Page::Pull => tr!("github.section.pulls"),
		Page::Issues | Page::Issue => tr!("github.section.issues"),
		Page::Runs | Page::Run => tr!("github.section.runs"),
	};
	let leaf = match target {
		Target::Pull { number, .. } | Target::Issue { number, .. } => format!("#{number}"),
		Target::Run { .. } => app
			.github
			.get::<crate::github::model::RunDetail>(&super::primary(target))
			.map_or_else(
				|| tr!("github.head.run").into_owned(),
				|d| tr!("github.head.run_number", number = d.run.run_number),
			),
		_ => String::new(),
	};
	let main = super::primary(target);
	let busy = app.github.slot(&main).is_some_and(|s| s.busy);
	let bar = Bar {
		history: (!block.back.is_empty(), !block.forward.is_empty()),
		repo: repo.to_string(),
		repo_url: pulls(repo).url(),
		section: section.into_owned(),
		leaf,
		busy,
		url: target.url(),
	};
	ui!(retain &mut app.ui, host =>
		<Toolbar props={(id, bar)} on:action={move |doc, _, action: &BarAction| {
			let action = action.clone();
			crate::view::defer(doc, move |app| match action {
				BarAction::Back => super::back(app, id),
				BarAction::Forward => super::forward(app, id),
				BarAction::Sections(anchor) => sections(app, id, anchor),
				BarAction::Reload => super::reload(app, id),
				BarAction::External => super::external(app, id),
			});
			true
		}}/>
	);
}

/// The repository's open pull requests.
fn pulls(repo: &Repo) -> Target {
	Target::Pulls { repo: repo.clone(), state: State::Open, query: String::new() }
}

/// The section crumb's menu: the repository's pull requests, issues and
/// Actions runs, the current one checked.
fn sections(app: &mut Tern, id: u64, anchor: NodeId) {
	let Some(block) = app.session.pane(id).and_then(|p| p.github()) else {
		return;
	};
	let repo = block.target.repo().clone();
	let here = match block.target.page() {
		Page::Pull => Page::Pulls,
		Page::Issue => Page::Issues,
		Page::Run => Page::Runs,
		list => list,
	};
	let lists = [
		(Page::Pulls, Icon::PullRequest, tr!("github.section.pulls"), pulls(&repo)),
		(Page::Issues, Icon::Issue, tr!("github.section.issues"), Target::Issues {
			repo:  repo.clone(),
			state: State::Open,
			query: String::new(),
		}),
		(Page::Runs, Icon::Workflow, tr!("github.section.runs"), Target::Runs {
			repo:   repo.clone(),
			filter: RunFilter::default(),
		}),
	];
	let items = lists
		.into_iter()
		.map(|(page, icon, label, target)| {
			let item = MenuItem::new(label).on_click(move |doc| {
				let target = target.clone();
				crate::view::defer(doc, move |app| super::navigate(app, id, target));
			});
			if page == here {
				item.lead(Icon::Check)
			} else {
				item.lead(icon)
			}
		})
		.collect();
	super::super::menus::toggle_below(app, anchor, items);
}

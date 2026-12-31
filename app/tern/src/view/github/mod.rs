//! GitHub blocks (`Body::GitHub`): a github.com repository's pull requests,
//! issues and Actions runs drawn natively, each with its list.
//!
//! A block shows one page ([`Target`]): its toolbar ([`head`]) over
//! the page's view: the lists ([`list`]), a pull
//! request ([`pull`]: its conversation and the [`commits`], [`checks`] and
//! [`files`] tabs), an issue ([`issue`]) or a run ([`run`]). Pull requests
//! and issues share their conversation ([`timeline`]), the facts beside it
//! ([`rail`]) and the comment form ([`compose`]). What a page shows comes
//! from the window's cache of `gh` answers ([`crate::github`],
//! `Tern::github`): the page's main answer gates it (while it loads or
//! when `gh` is missing, signed out or failing, a state card stands in its
//! place, [`note_sync`]), the rest each page asks for itself.
//!
//! github.com links clicked anywhere in Tern open here ([`route`]) unless
//! Settings › General › Links › Open GitHub pages in Tern is off; ⌥ with the
//! click opens them where web links open. Links inside a block (its
//! Markdown, its rows' `data-href`) take the same way, so a page's links
//! move the block along its history.

mod checks;
mod commits;
mod compose;
mod files;
mod head;
mod issue;
mod list;
mod more;
mod parts;
mod patch;
mod pull;
mod rail;
mod run;
mod timeline;
#[cfg(native)]
pub mod world;

use serde_json::{Value, json};
use stencil_i18n::tr;
use stencil_kit::ToastLevel;
use stencil_termview::GridMenu;
use stencil_ui::{
	Document, Event, EventKind, Key, Modifiers, NodeId, PointerButton, Sheet, Tag, sheet, ui,
};
use tern_icons::Icon;

use super::{Tern, services::Capability};
use crate::{
	github::{Act, Fail, Page, Query, Repo, Slot, State, Target, model},
	session::{GitHubBlock, Pane, file::Where, hosts::on_this_machine},
};

/// The toolbar, the state card and what every page shares.
const PANE: Sheet = sheet!("../../../styles/github.css");
/// The lists.
const LIST: Sheet = sheet!("../../../styles/github-list.css");
/// Pull request and issue pages.
const PULL: Sheet = sheet!("../../../styles/github-pull.css");
/// Run pages.
const RUN: Sheet = sheet!("../../../styles/github-run.css");
/// A pull request's Commits, Checks and Files changed tabs.
const TABS: Sheet = sheet!("../../../styles/github-tabs.css");

/// How long a list's answer stands before a visit asks again (ms).
pub(super) const FRESH_LIST: f64 = 60_000.0;
/// How long a page's answer stands (ms).
pub(super) const FRESH_PAGE: f64 = 30_000.0;
/// How often a page with something running asks again (ms): a run in
/// progress, checks pending.
pub(super) const FRESH_LIVE: f64 = 8_000.0;
/// How long a repository's facts stand (ms).
const FRESH_REPO: f64 = 600_000.0;

/// A list whose repository a remote pane's host was asked for ([`list`]).
pub struct Finding {
	/// The pane it was asked from.
	pane: u64,
	/// The list to open.
	page: Page,
	/// The host's answer.
	rx:   flume::Receiver<Result<Option<Repo>, String>>,
}

/// A mounted GitHub block.
pub struct GitHubView {
	/// The block's root (`.gh`), which takes its keys.
	root:    NodeId,
	/// The pane header's glyph.
	glyph:   NodeId,
	/// The toolbar's host.
	head:    NodeId,
	/// The state card's host.
	note:    NodeId,
	/// The page's host.
	page:    NodeId,
	/// The page drawn in `page`.
	shown:   Option<Page>,
	/// The glyph's icon.
	icon:    Icon,
	/// The timer that draws a live page again.
	tick:    Option<stencil_ui::TimerId>,
	/// The lists' own state.
	list:    list::State,
	/// A pull request page's own state.
	pull:    pull::State,
	/// An issue page's own state.
	issue:   issue::State,
	/// A run page's own state.
	run:     run::State,
	/// A pull request's Commits tab's own state.
	commits: commits::State,
	/// A pull request's Files changed tab's own state.
	files:   files::State,
}

impl GitHubView {
	/// Whether keyboard focus is inside the block.
	fn holds_focus(&self, ui: &Document) -> bool {
		ui.focused()
			.is_some_and(|f| f == self.root || ui.ancestors(f).any(|a| a == self.root))
	}

	/// Gives the block's root the keys.
	fn focus(&self, ui: &mut Document) {
		ui.focus(self.root);
	}
}

/// The GitHub block's stage registration.
pub(in crate::view) static FACTORY: super::block::Factory = super::block::Factory {
	accepts: |_, pane| pane.is_github(),
	prepare: None,
	mount:   |mut cx| {
		let icon = cx
			.pane
			.github()
			.map_or(Icon::PullRequest, GitHubBlock::icon);
		cx.chrome(icon, "github");
		Box::new(mount(cx.ui, cx.slots.body, cx.slots.glyph, cx.pane.id, icon))
	},
	sync:    Some(sync),
	detach:  None,
	focus:   Some(|app, id| {
		super::block::take_keys(app, id, GitHubView::holds_focus, GitHubView::focus);
	}),
	fit:     None,
	head:    None,
	phone:   None,
};

/// Mounts GitHub block `id`'s skeleton into its pane `body`.
fn mount(ui: &mut Document, body: NodeId, glyph: NodeId, id: u64, icon: Icon) -> GitHubView {
	let (mut head, mut note, mut page) = (None, None, None);
	let root = ui!(retain ui, body =>
		<div class="gh" tabindex="-1">
			<div class="gh-head" ref={&mut head}/>
			<div class="gh-note" ref={&mut note}/>
			<div class="gh-page" ref={&mut page}/>
		</div>
	);
	ui.attach_component_sheets(root, "tn-github", &[
		PANE,
		LIST,
		PULL,
		super::diff::SHEET,
		TABS,
		RUN,
	]);
	ui.on(root, EventKind::KeyDown, move |doc, ev| keys(doc, id, ev));
	links(ui, root, id);
	GitHubView {
		root,
		glyph,
		head: head.expect("mounted"),
		note: note.expect("mounted"),
		page: page.expect("mounted"),
		shown: None,
		icon,
		tick: None,
		list: list::State::default(),
		pull: pull::State::default(),
		issue: issue::State::default(),
		run: run::State::default(),
		commits: commits::State::default(),
		files: files::State::default(),
	}
}

/// Installs the cache's worker line: answers wake the window and land at
/// [`poll`]. Desktop windows ask `gh`; headless sessions ask nothing until
/// a scenario names fixtures (`github fixtures DIR`).
pub(in crate::view) fn install(app: &mut Tern) {
	app.subscribe(app.stage.root(), &[Capability::GitHub], poll);
	let wake = app.service_wake(Capability::GitHub);
	let source = if cfg!(desktop) && !app.session.ephemeral() {
		crate::github::Source::Gh
	} else {
		crate::github::Source::Off
	};
	app.github.start(source, wake);
}

/// Takes what landed: answers show on the next presentation; each change
/// that finished says how it went in a toast; a repository a host named
/// opens its list.
fn poll(app: &mut Tern) {
	poll_finding(app);
	let now = app.ui.now;
	for crate::github::Acted { act, result } in app.github.poll(now) {
		match result {
			Ok(()) => stencil_kit::toast_level(&mut app.ui, ToastLevel::Success, &done(&act), ""),
			Err(fail) => {
				let why = match &fail {
					Fail::Gh(why) => why.trim().to_owned(),
					other => failure(other).0.into_owned(),
				};
				stencil_kit::toast_level(&mut app.ui, ToastLevel::Error, &failed(&act), &why);
			},
		}
	}
}

/// What a toast says once `act` is done.
fn done(act: &Act) -> String {
	use crate::github::query::{MergeMethod, Verdict};
	let n = act.number().or_else(|| act.run()).unwrap_or_default();
	match act {
		Act::Comment { .. } => tr!("github.act.commented", number = n),
		Act::Review { verdict: Verdict::Approve, .. } => tr!("github.act.approved", number = n),
		Act::Review { verdict: Verdict::RequestChanges, .. } => {
			tr!("github.act.requested_changes", number = n)
		},
		Act::Review { verdict: Verdict::Comment, .. } => tr!("github.act.reviewed", number = n),
		Act::Merge { auto: true, .. } => tr!("github.act.auto_merge", number = n),
		Act::Merge { method: MergeMethod::Squash, .. } => tr!("github.act.squashed", number = n),
		Act::Merge { method: MergeMethod::Rebase, .. } => tr!("github.act.rebased", number = n),
		Act::Merge { .. } => tr!("github.act.merged", number = n),
		Act::DisableAutoMerge { .. } => tr!("github.act.auto_merge_off", number = n),
		Act::SetOpen { open: true, .. } => tr!("github.act.reopened", number = n),
		Act::SetOpen { .. } => tr!("github.act.closed", number = n),
		Act::Draft { draft: true, .. } => tr!("github.act.drafted", number = n),
		Act::Draft { .. } => tr!("github.act.ready", number = n),
		Act::Edit { .. } => tr!("github.act.edited", number = n),
		Act::Rerun { .. } | Act::RerunJob { .. } => tr!("github.act.rerun").into_owned(),
		Act::Cancel { .. } => tr!("github.act.cancelled").into_owned(),
	}
}

/// What a toast says when `act` failed.
fn failed(act: &Act) -> String {
	let n = act.number().unwrap_or_default();
	match act {
		Act::Comment { .. } | Act::Review { .. } => tr!("github.act.cannot_comment", number = n),
		Act::Merge { .. } | Act::DisableAutoMerge { .. } => {
			tr!("github.act.cannot_merge", number = n)
		},
		Act::Rerun { .. } | Act::RerunJob { .. } | Act::Cancel { .. } => {
			tr!("github.act.cannot_run").into_owned()
		},
		_ => tr!("github.act.cannot_change", number = n),
	}
}

/// The query a page cannot show without: its state card stands in for it
/// until answered.
fn primary(target: &Target) -> Query {
	match target {
		Target::Pulls { repo, state, query } | Target::Issues { repo, state, query } => {
			Query::Search {
				repo:  repo.clone(),
				pulls: target.page() == Page::Pulls,
				state: *state,
				query: query.clone(),
				after: None,
			}
		},
		Target::Runs { repo, filter } => Query::Runs(repo.clone(), filter.clone(), 1),
		Target::Pull { repo, number, .. } => Query::Pull(repo.clone(), *number),
		Target::Issue { repo, number } => Query::Issue(repo.clone(), *number),
		Target::Run { repo, id, .. } => Query::Run(repo.clone(), *id),
	}
}

/// Draws GitHub block `id`: its toolbar, then its page once the page's
/// main answer is in, else the state card.
pub fn sync(app: &mut Tern, id: u64) {
	let Some(block) = app.session.pane(id).and_then(Pane::github).cloned() else {
		return;
	};
	let target = &block.target;
	let now = app.ui.now;
	app.github
		.want(&Query::Repo(target.repo().clone()), now, FRESH_REPO);
	let main = primary(target);
	let fresh = if target.page().is_list() {
		FRESH_LIST
	} else {
		FRESH_PAGE
	};
	app.github.want(&main, now, fresh);
	let Some(view) = app.stage.registered_mut::<GitHubView>(id) else {
		return;
	};
	let (glyph, head, note, page) = (view.glyph, view.head, view.note, view.page);
	if view.icon != block.icon() {
		view.icon = block.icon();
		super::stage::patch_glyph(&mut app.ui, glyph, view.icon);
	}
	if view.shown != Some(target.page()) {
		view.shown = Some(target.page());
		for child in app.ui.children(page).to_vec() {
			app.ui.remove(child);
		}
	}
	head::sync(app, id, head, &block);
	let slot = app.github.slot(&main).cloned().unwrap_or_default();
	let ready = slot.data.is_some();
	// An issue number that is a pull request's shows as one.
	if let Target::Issue { repo, number } = target
		&& app
			.github
			.get::<model::Issue>(&main)
			.is_some_and(model::Issue::is_pull)
	{
		let pull = Target::Pull {
			repo:   repo.clone(),
			number: *number,
			tab:    crate::github::PullTab::default(),
		};
		let id_ = id;
		crate::view::defer(&mut app.ui, move |app| {
			app.session.update_github(id_, |b| {
				b.target = pull;
			});
			app.render();
		});
		return;
	}
	note_sync(app, id, note, target, &slot, ready);
	app.ui.toggle_class(page, "gone", !ready);
	if ready {
		match target.page() {
			Page::Pulls | Page::Issues | Page::Runs => list::sync(app, id, page, target),
			Page::Pull => pull::sync(app, id, page, target),
			Page::Issue => issue::sync(app, id, page, target),
			Page::Run => run::sync(app, id, page, target),
		}
	}
	if let Some(title) = title(app, target)
		&& title != block.title
	{
		crate::view::defer(&mut app.ui, move |app| {
			app.session.update_github(id, |b| b.title = title);
			app.render();
		});
	}
}

impl Page {
	/// Whether it is one of the lists.
	pub(super) const fn is_list(self) -> bool {
		matches!(self, Self::Pulls | Self::Issues | Self::Runs)
	}
}

/// What the block's tab and header call `target` once its answer is in:
/// `#91 Fix the flaky tests`, a run's title, or the list's name.
fn title(app: &Tern, target: &Target) -> Option<String> {
	let main = primary(target);
	Some(match target {
		Target::Pulls { .. } => tr!("github.section.pulls").into_owned(),
		Target::Issues { .. } => tr!("github.section.issues").into_owned(),
		Target::Runs { .. } => tr!("github.section.runs").into_owned(),
		Target::Pull { .. } => {
			let pull = app.github.get::<model::Pull>(&main)?;
			format!("#{} {}", pull.number, pull.title)
		},
		Target::Issue { .. } => {
			let issue = app.github.get::<model::Issue>(&main)?;
			format!("#{} {}", issue.number, issue.title)
		},
		Target::Run { .. } => app
			.github
			.get::<model::RunDetail>(&main)?
			.run
			.display_title
			.clone(),
	})
}

/// The state card while `target`'s main answer (`slot`) is not in: a
/// skeleton while it loads, else why it is not (no `gh`, signed out, no
/// GitHub here, `gh`'s own error) and what fixes it. Nothing once `ready`;
/// a failed refresh of a shown page stays quiet (its older answer shows).
fn note_sync(app: &mut Tern, id: u64, host: NodeId, target: &Target, slot: &Slot, ready: bool) {
	let fail = slot.fail.clone().filter(|_| !ready);
	let loading = !ready && fail.is_none();
	let list = target.page().is_list();
	let (title, sub) = fail.as_ref().map_or_default(failure);
	let (title, sub) = (title.into_owned(), sub.into_owned());
	let detail = match &fail {
		Some(Fail::Gh(why)) => why.trim().to_owned(),
		_ => String::new(),
	};
	let signed_out = fail == Some(Fail::SignedOut);
	// A window that asks GitHub nothing never will: no Try again there.
	let retry = matches!(fail, Some(Fail::NoGh | Fail::Gh(_)));
	let url = target.url();
	ui!(retain &mut app.ui, host =>
		<div class="gh-state-wrap" class:gone={ready}>
			<div class="gh-skel" class:gone={!loading} class:list={list} aria-busy="true">
				for row in 0..6u8, key = row {
					<div class="gh-skel-row">
						<span class="gh-skel-dot"/>
						<span class="gh-skel-bar" style:--w={SKELETON[usize::from(row)]}/>
					</div>
				}
			</div>
			<div class="gh-state" class:gone={fail.is_none()} role="alert">
				<span class="gh-state-ico" aria-hidden="true"><i:warn/></span>
				<div class="gh-state-title">{title}</div>
				<div class="gh-state-sub">{sub}</div>
				<pre class="gh-state-err" class:gone={detail.is_empty()}>{detail}</pre>
				<div class="gh-state-acts">
					<button class="btn sm" class:gone={!signed_out} type="button"
						on:click={move |doc: &mut Document, _: &mut Event| {
							crate::view::defer(doc, move |app| sign_in(app, id));
						}}>{tr!("github.note.sign_in")}</button>
					<button class="btn sm" class:gone={!retry} type="button"
						on:click={move |doc: &mut Document, _: &mut Event| {
							crate::view::defer(doc, move |app| reload(app, id));
						}}>{tr!("github.note.retry")}</button>
					<button class="btn sm quiet" type="button" data-href={url.clone()}>
						{tr!("github.head.open_on_github")}</button>
				</div>
			</div>
		</div>
	);
}

/// The skeleton rows' widths while a page loads.
const SKELETON: [&str; 6] = ["72%", "58%", "66%", "44%", "61%", "50%"];

/// A failure's title and what fixes it.
fn failure(fail: &Fail) -> (std::borrow::Cow<'static, str>, std::borrow::Cow<'static, str>) {
	match fail {
		Fail::NoGh => (tr!("github.note.no_gh"), tr!("github.note.no_gh_sub")),
		Fail::SignedOut => (tr!("github.note.signed_out"), tr!("github.note.signed_out_sub")),
		Fail::Unavailable => (tr!("github.note.unavailable"), tr!("github.note.unavailable_sub")),
		Fail::Gh(_) => (tr!("github.note.failed"), tr!("github.note.failed_sub")),
	}
}

/// Signs `gh` in: a tab beside the block runs `gh auth login`, whose
/// prompts the user answers there.
///
/// On Windows, when native `gh` is not installed and a default WSL distribution
/// is registered, runs `gh auth login` inside that distribution's login shell
/// so it authenticates the same `gh` that [`crate::github::query`] invokes.
fn sign_in(app: &mut Tern, id: u64) {
	let cwd = app.session.pane(id).map(|p| p.dir.path.clone());
	#[cfg(windows)]
	if crate::session::hosts::on_this_machine(crate::session::hosts::host_of(app.session.space))
		&& !crate::github::query::native_gh_installed()
		&& let Some(distro) = crate::pathlink::default_distro()
	{
		let args = crate::github::query::wsl_gh_interactive_args(distro, "/tmp", &[
			"auth",
			"login",
			"--hostname",
			"github.com",
			"--web",
		]);
		app.session
			.new_tab_program(cwd, String::from("wsl.exe"), args);
		app.render();
		return;
	}
	app.session.new_tab_with(crate::session::Launch {
		cwd,
		command: Some(String::from("gh auth login --hostname github.com --web")),
		..Default::default()
	});
	app.render();
}

/// Shows `target` in GitHub block `id`, history kept.
pub(super) fn navigate(app: &mut Tern, id: u64, target: Target) {
	if app.session.navigate_github(id, target) {
		app.render();
	}
}

/// Back in GitHub block `id`'s history.
pub(super) fn back(app: &mut Tern, id: u64) {
	if app.session.update_github(id, GitHubBlock::back) == Some(true) {
		app.render();
	}
}

/// Forward in GitHub block `id`'s history.
pub(super) fn forward(app: &mut Tern, id: u64) {
	if app.session.update_github(id, GitHubBlock::forward) == Some(true) {
		app.render();
	}
}

/// Asks GitHub block `id`'s page and everything it shows again.
pub(super) fn reload(app: &mut Tern, id: u64) {
	let Some(target) = app
		.session
		.pane(id)
		.and_then(Pane::github)
		.map(|b| b.target.clone())
	else {
		return;
	};
	let repo = target.repo().clone();
	let number = match &target {
		Target::Pull { number, .. } | Target::Issue { number, .. } => Some(*number),
		_ => None,
	};
	let run = match &target {
		Target::Run { id, .. } => Some(*id),
		_ => None,
	};
	let page = target.page();
	app.github.invalidate(|q| {
		q.repo() == &repo
			&& match q {
				Query::Repo(_) => false,
				Query::Search { pulls, .. } => page.is_list() && *pulls == (page == Page::Pulls),
				Query::Runs(..) | Query::Workflows(_) => page == Page::Runs,
				Query::Pull(_, n)
				| Query::Issue(_, n)
				| Query::Timeline(_, n)
				| Query::ReviewComments(_, n)
				| Query::Diff(_, n) => Some(*n) == number,
				Query::File { .. } => false,
				Query::Run(_, r) | Query::Log { run: r, .. } => Some(*r) == run,
			}
	});
	app.github.reload(&primary(&target));
	app.render();
}

/// Opens GitHub block `id`'s page in the default browser (the toolbar's ↗).
pub(super) fn external(app: &mut Tern, id: u64) {
	if let Some(block) = app.session.pane(id).and_then(Pane::github) {
		app.system.open_url(block.target.url());
	}
}

/// Runs `act` for GitHub block `id`'s page; a toast says how it went.
pub(super) fn act(app: &mut Tern, act: Act) {
	app.github.act(act);
	app.render();
}

/// Draws GitHub block `id` again in `ms` of app time (a page with something
/// running asks again then); one timer per block.
pub(super) fn again_in(app: &mut Tern, id: u64, ms: f64) {
	let Some(view) = app.stage.registered_mut::<GitHubView>(id) else {
		return;
	};
	let root = view.root;
	if let Some(timer) = view.tick.take() {
		app.ui.cancel_timer_for(root, timer);
	}
	let timer = app
		.ui
		.after_for(root, ms, |doc| crate::view::defer(doc, Tern::render));
	if let Some(view) = app.stage.registered_mut::<GitHubView>(id) {
		view.tick = Some(timer);
	}
}

/// The block's keys: ⌘[ and ⌘] go back and forward, ⌘R reloads.
fn keys(doc: &mut Document, id: u64, ev: &mut Event) {
	let Some(key) = ev.key else {
		return;
	};
	let Modifiers { primary, shift, alt, .. } = ev.mods;
	if !primary || shift || alt {
		return;
	}
	let run: fn(&mut Tern, u64) = match key {
		Key::Char('[') => back,
		Key::Char(']') => forward,
		Key::Char('r') => reload,
		_ => return,
	};
	ev.prevent();
	ev.stop();
	crate::view::defer(doc, move |app| run(app, id));
}

/// Makes links inside block `id` (Markdown links, references, rows'
/// `data-href`) open as a pane's do ([`super::open_url`]): a GitHub page
/// moves the block along, ⌥ opens it as a web page, anything else opens
/// where links open; a secondary press opens the link's menu, and off a
/// link the pane menu (Copy over a selection in the block). A click on a
/// button inside a link is the button's, and a click that ended a text
/// selection opens nothing.
fn links(ui: &mut Document, root: NodeId, id: u64) {
	ui.on(root, EventKind::Click, move |doc, ev| {
		let Some(url) = link(doc, ev.target) else {
			return;
		};
		if !stencil_ui::input::selection_text(doc).is_empty() {
			return;
		}
		ev.prevent();
		ev.stop();
		let mods = ev.mods;
		crate::view::defer(doc, move |app| super::open_url(app, id, &url, mods));
	});
	ui.on(root, EventKind::PointerDown, move |doc, ev| {
		let ctrl_click = cfg!(target_os = "macos") && ev.mods.secondary;
		if ev.button != PointerButton::Secondary && !ctrl_click {
			return;
		}
		// A text field's press is its own (its menu, its caret).
		if doc.closest(ev.target, "input,textarea").is_some() {
			return;
		}
		ev.prevent();
		ev.stop();
		let (x, y) = (ev.x, ev.y);
		let Some(url) = link(doc, ev.target) else {
			crate::view::defer(doc, move |app| {
				let selected = selection(app, id).is_some();
				super::menus::pane_menu(app, id, GridMenu { x, y, selected, ..GridMenu::default() });
			});
			return;
		};
		crate::view::defer(doc, move |app| {
			let target = app.session.settings.link_target;
			let mut items = super::menus::link_items(app, id, url, false, target);
			items.pop();
			super::menus::open_at(app, x, y, items);
		});
	});
}

/// The text selected inside GitHub block `id`, when there is some.
fn selection(app: &Tern, id: u64) -> Option<String> {
	let root = app.stage.registered::<GitHubView>(id)?.root;
	let sel = app.ui.input().selection()?;
	let inside = sel.anchor != sel.focus
		&& app.ui.contains(sel.anchor.node)
		&& app.ui.ancestors(sel.anchor.node).any(|a| a == root);
	inside
		.then(|| stencil_ui::input::selection_text(&app.ui))
		.filter(|text| !text.is_empty())
}

/// Copies the text selected inside GitHub block `id` (⌘C, the pane menu's
/// Copy); false when none is, or a text field has the keys (it copies its
/// own selection).
pub fn copy(app: &mut Tern, id: u64) -> bool {
	let field = app
		.ui
		.focused()
		.is_some_and(|f| app.ui.node(f).tag().is_some_and(Tag::is_text_field));
	let Some(text) = selection(app, id).filter(|_| !field) else {
		return false;
	};
	app.ui.copy(text);
	true
}

/// The link the element `node` is part of, unless a button between them
/// takes the click.
fn link(doc: &Document, node: NodeId) -> Option<String> {
	let url = stencil_termview::link_at(doc, node)?;
	let el = doc.closest(node, "[data-href],a[href]")?;
	let button = doc.closest(node, "button");
	let inner_button = button.is_some_and(|b| b != el && doc.ancestors(b).any(|a| a == el));
	(!inner_button).then_some(url)
}

/// Opens the find in the job's log GitHub block `id` shows.
pub fn find_in_log(app: &mut Tern, id: u64) {
	run::open_find(app, id);
}

/// Whether that find is open.
pub fn finding_in_log(app: &Tern, id: u64) -> bool {
	run::finding(app, id)
}

/// Closes that find.
pub fn close_find(app: &mut Tern, id: u64) {
	if run::finding(app, id) {
		run::toggle_find(app, id);
	}
}

/// Opens `target` in a GitHub block ([`crate::session::Session::open_github`]:
/// the focused one, one in the tab, else a new one beside the focused
/// pane).
pub fn open(app: &mut Tern, target: Target) {
	app.session.open_github(target, Where::Beside);
	app.render();
}

/// Opens web link `url` in a GitHub block when it is a GitHub page this
/// window can show and Settings › General › Links › GitHub pages lets it.
///
/// Pane `id` (a click's pane) moves along when it is a GitHub block. False
/// when the link is no such page, so the caller opens it as before.
pub fn route(app: &mut Tern, id: u64, url: &str) -> bool {
	if !app.session.settings.github_links || !app.github.online() {
		return false;
	}
	let Some(target) = Target::parse(url) else {
		return false;
	};
	if app.session.pane(id).is_some_and(Pane::is_github) {
		app.session.focus(id);
		navigate(app, id, target);
	} else {
		open(app, target);
	}
	true
}

/// Opens the focused pane's repository's `page` list (the palette's List
/// pull requests, List issues, List Actions runs).
///
/// The repository of the focused GitHub block, else of the checkout the
/// focused pane is in. A remote pane's host names its own: the list opens
/// once it answers ([`poll_finding`]).
pub fn list(app: &mut Tern, page: Page) {
	app.github_finding = None;
	let repo = match app.session.focused() {
		Some(pane) if let Some(block) = pane.github() => Some(block.target.repo().clone()),
		Some(pane) => match super::git::pane_host(app, pane) {
			Ok(host) if on_this_machine(host) => crate::github::repo_at(&pane.dir.path),
			Ok(host) => {
				let pane = pane.id;
				let (tx, rx) = flume::bounded(1);
				let wake = app.service_wake(Capability::GitHub);
				app.github_finding = Some(Finding { pane, page, rx });
				app.session.find_github(
					host,
					pane,
					Box::new(move |found| {
						let _ = tx.send(found);
						wake.wake();
					}),
				);
				return;
			},
			Err(why) => {
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					&tr!("github.cannot_find_repo"),
					&why,
				);
				return;
			},
		},
		None => None,
	};
	show_list(app, repo, page);
}

/// Opens the list a remote pane's host named the repository of, or says in
/// a toast why it cannot. A user who went on to another pane meanwhile is
/// left there: nothing opens.
fn poll_finding(app: &mut Tern) {
	let Some(finding) = &app.github_finding else {
		return;
	};
	let (pane, page) = (finding.pane, finding.page);
	let found = match finding.rx.try_recv() {
		Ok(found) => found,
		Err(flume::TryRecvError::Empty) => return,
		// The connection went with the ask: nobody answers.
		Err(flume::TryRecvError::Disconnected) => {
			app.github_finding = None;
			return;
		},
	};
	app.github_finding = None;
	if app.session.focus_id() != Some(pane) {
		tracing::debug!(pane, "the user left the pane a GitHub list was asked from");
		return;
	}
	match found {
		Ok(repo) => show_list(app, repo, page),
		Err(why) => stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("github.cannot_find_repo"),
			&why,
		),
	}
}

/// Opens `repo`'s `page` list; without one, says that the focused pane's
/// folder has no github.com remote.
fn show_list(app: &mut Tern, repo: Option<Repo>, page: Page) {
	let Some(repo) = repo else {
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("github.no_repo"),
			&tr!("github.no_repo_sub"),
		);
		return;
	};
	let target = match page {
		Page::Issues | Page::Issue => {
			Target::Issues { repo, state: State::Open, query: String::new() }
		},
		Page::Runs | Page::Run => Target::Runs { repo, filter: crate::github::RunFilter::default() },
		Page::Pulls | Page::Pull => Target::Pulls { repo, state: State::Open, query: String::new() },
	};
	open(app, target);
}

/// Whether the palette offers the GitHub lists: in windows that ask
/// GitHub.
pub fn available(app: &Tern) -> bool {
	app.github.online()
}

/// What GitHub block `id` shows, for `tern read` and Carly: its page's
/// address, kind and title.
pub fn read(app: &Tern, id: u64) -> Value {
	let Some(block) = app.session.pane(id).and_then(Pane::github) else {
		return json!({});
	};
	json!({
		"url": block.target.url(),
		"page": format!("{:?}", block.target.page()).to_ascii_lowercase(),
		"title": block.name(),
	})
}

#[cfg(all(test, native))]
mod tests {
	use stencil_ui::{InputEvent, Modifiers, Pointer, PointerButton};

	use crate::{
		github::{PullTab, Repo, Source, Target},
		session::{GitHubBlock, Session},
		settings::Settings,
		view::Tern,
	};

	/// A window whose GitHub answers come from an empty fixture folder, so
	/// it shows GitHub pages.
	fn window() -> (Tern, tempfile::TempDir) {
		let dir = tempfile::tempdir().expect("temp dir");
		let mut app = Tern::new(Session::new(Settings::default(), dir.path().to_owned(), true));
		app.poll();
		app.ui.update(0.0);
		app.ui.run_callbacks();
		app.drain_deferred();
		app.github
			.start(Source::Fixtures(dir.path().to_owned()), stencil_thread::Wake::default());
		(app, dir)
	}

	/// Lets the window take what landed and draw it.
	fn pump(app: &mut Tern) {
		super::poll(app);
		app.poll();
		app.ui.update(app.ui.now + 16.0);
		app.ui.run_callbacks();
		app.drain_deferred();
	}

	/// `button` pressed at `from`, dragged to `to` and let go there.
	fn press(app: &mut Tern, button: PointerButton, from: (f32, f32), to: (f32, f32)) {
		let (pointer, mods) = (Pointer::MOUSE, Modifiers::default());
		let (x, y) = from;
		app.ui
			.handle_input(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		let (x, y) = to;
		app.ui
			.handle_input(InputEvent::PointerMove { x, y, pointer, mods });
		app.ui
			.handle_input(InputEvent::PointerUp { x, y, button, pointer, mods });
		pump(app);
	}

	/// The center of `node`'s box.
	fn center(app: &mut Tern, node: stencil_ui::NodeId) -> (f32, f32) {
		app.ui.rect(node).raw().center().into()
	}

	/// The GitHub blocks open, in order.
	fn blocks(app: &Tern) -> Vec<GitHubBlock> {
		app.session
			.panes
			.iter()
			.filter_map(|p| p.github().cloned())
			.collect()
	}

	#[test]
	fn toolbar_close_leaves_the_focused_terminal_beside_it_open() {
		let (mut app, _dir) = window();
		app.ui.set_viewport(1400.0, 900.0, 1.0);
		let term = app.session.focus_id().expect("a terminal");
		let repo = Repo::new("stencil-hq", "tern");
		super::open(&mut app, Target::Pull { repo, number: 91, tab: PullTab::Conversation });
		app.session.focus(term);
		app.render();
		stencil_window::update(&mut app, 1000.0);

		let close = app.ui.query_all(".gh-tb .tn-bar-x").unwrap()[0];
		let at = center(&mut app, close);
		press(&mut app, PointerButton::Primary, at, at);

		assert!(blocks(&app).is_empty());
		assert_eq!(app.session.focus_id(), Some(term));
	}

	#[test]
	fn right_click_copy_copies_the_text_selected_in_the_block() {
		let (mut app, _dir) = window();
		app.ui.set_viewport(1600.0, 1000.0, 1.0);
		let repo = Repo::new("stencil-hq", "tern");
		super::open(&mut app, Target::Pull { repo, number: 91, tab: PullTab::Conversation });
		// The empty fixture folder has no answer: the block says why.
		for _ in 0..400 {
			pump(&mut app);
			if !app.github.busy() {
				break;
			}
			std::thread::sleep(std::time::Duration::from_millis(5));
		}
		pump(&mut app);
		let title = app.ui.query_all(".gh-state-title").expect("selector")[0];
		let text = app.ui.text_content(title);
		assert!(!text.is_empty());
		let r = app.ui.rect(title).raw();
		let y = r.center().y;
		press(&mut app, PointerButton::Primary, (r.x + 1.0, y), (r.right() - 1.0, y));
		let at = center(&mut app, title);
		press(&mut app, PointerButton::Secondary, at, at);
		let menu = app.menus.root().expect("the pane menu");
		let copy = app
			.ui
			.query_all_in(menu, "[role=menuitem]")
			.expect("selector")
			.into_iter()
			.find(|&row| app.ui.text_content(row).starts_with("Copy"))
			.expect("Copy over the selection");
		let at = center(&mut app, copy);
		press(&mut app, PointerButton::Primary, at, at);
		assert_eq!(app.ui.copied(), Some(text.as_str()));
	}

	/// Pumps until every answer asked for landed and shows, highlighting
	/// included.
	fn settle(app: &mut Tern) {
		for _ in 0..1000 {
			pump(app);
			if !app.github.busy() && !stencil_highlight::settle() {
				break;
			}
			std::thread::sleep(std::time::Duration::from_millis(2));
		}
		for _ in 0..4 {
			pump(app);
		}
	}

	/// The texts of the elements `selector` picks, in order.
	fn texts(app: &Tern, selector: &str) -> Vec<String> {
		let found = app.ui.query_all(selector).expect("selector");
		found.into_iter().map(|n| app.ui.text_content(n)).collect()
	}

	#[cfg(desktop)]
	#[test]
	fn github_lists_open_from_a_remote_pane_for_the_repository_its_host_names() {
		use std::fs;

		use stencil_harness::{Session as Harness, Viewport};
		use stencil_i18n::tr;

		let dir = tempfile::tempdir().expect("checkout");
		let git = dir.path().join(".git");
		fs::create_dir_all(git.join("objects")).expect("objects");
		fs::create_dir_all(git.join("refs")).expect("refs");
		fs::write(git.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
		fs::write(
			git.join("config"),
			"[remote \"origin\"]\n\turl = git@github.com:stencil-hq/tern.git\n",
		)
		.expect("a GitHub origin");
		let mut window = Harness::<Tern>::new(Vec::new()).expect("a GPU and a boot");
		let viewport = Viewport { width: 900.0, height: 700.0, scale: 1.0 };
		window
			.open("github-remote", dir.path().to_owned(), viewport, false, "")
			.expect("a window");
		let run = |window: &mut Harness<Tern>, line: &str| {
			let (result, _) = window.control(line);
			result.unwrap_or_else(|e| panic!("{line}: {e}"));
		};
		for line in [
			"locale en",
			"ready",
			"github fixtures goldens/fixtures/github",
			"remote loopback can@devbox",
		] {
			run(&mut window, line);
		}
		let remote_pane = |window: &mut Harness<Tern>, dir: &std::path::Path| {
			let app = window.app();
			app.session.new_tab_in(dir.to_owned());
			let id = app.session.focus_id().expect("a pane");
			assert!(!super::on_this_machine(crate::session::hosts::host_of(id)));
			app.render();
			id
		};
		for (command, page) in [
			("List pull requests", "pulls"),
			("List issues", "issues"),
			("List Actions runs", "actions"),
		] {
			let pane = remote_pane(&mut window, dir.path());
			run(&mut window, &format!("palette {command}"));
			run(&mut window, "key Enter");
			run(&mut window, "github wait");
			let app = window.app();
			let block = app.session.focused().and_then(|p| p.github());
			let url = block.expect("a GitHub block").target.url();
			assert!(url.starts_with("https://github.com/stencil-hq/tern/"), "{command}: {url}");
			assert!(url.contains(page), "{command}: {url}");
			assert_ne!(app.session.focus_id(), Some(pane));
			assert!(texts(app, ".toast").is_empty(), "{command}");
		}
		let opened = blocks(window.app()).len();

		// Whoever moved on before the host answered stays where they are.
		let asked = remote_pane(&mut window, dir.path());
		let app = window.app();
		super::list(app, super::Page::Pulls);
		app.session.new_tab_in(dir.path().to_owned());
		// The keyboard moves along as the app draws: until then the pane left
		// would claim the focus back.
		app.render();
		let elsewhere = app.session.focus_id();
		assert_ne!(elsewhere, Some(asked));
		run(&mut window, "github wait");
		let app = window.app();
		assert_eq!(app.session.focus_id(), elsewhere);
		assert_eq!(blocks(app).len(), opened);

		let bare = tempfile::tempdir().expect("no checkout");
		remote_pane(&mut window, bare.path());
		run(&mut window, "palette List pull requests");
		run(&mut window, "key Enter");
		run(&mut window, "github wait");
		let app = window.app();
		assert_eq!(texts(app, ".toast [part=text]"), [tr!("github.no_repo")]);
		assert_eq!(blocks(app).len(), opened);
	}

	/// A pull request's diff: a thread shows under its line, one on the whole
	/// file above the diff, and an outdated one folded under what is left of
	/// its code, opening on a press; copying takes the code alone; opening a
	/// gap fetches the file, whose lines then show, highlighted, and which the
	/// rest of the file folds after.
	#[test]
	fn pull_request_diffs_hold_threads_and_open_their_gaps() {
		let (mut app, dir) = window();
		app.ui.set_viewport(1600.0, 1000.0, 1.0);
		let repo = dir.path().join("stencil-hq/tern");
		std::fs::create_dir_all(repo.join("contents/src")).expect("fixture dir");
		let pull = stencil_checkout::crate_dir!()
			.join("goldens/fixtures/github/stencil-hq/tern/pull-91.json");
		std::fs::copy(pull, repo.join("pull-91.json")).expect("fixture");
		let line = |i: u32| format!("let x{i} = {i};");
		let new: Vec<String> = (1..=60)
			.map(|i| {
				if i == 30 {
					"let y = 0;".to_owned()
				} else {
					line(i)
				}
			})
			.collect();
		std::fs::write(repo.join("contents/src/f.rs"), new.join("\n") + "\n").expect("fixture");
		let context = |range: std::ops::RangeInclusive<u32>| {
			range.fold(String::new(), |out, i| out + " " + &line(i) + "\n")
		};
		let diff = format!(
			"diff --git a/src/f.rs b/src/f.rs\n--- a/src/f.rs\n+++ b/src/f.rs\n@@ -27,7 +27,7 \
			 @@\n{}-{}\n+let y = 0;\n{}",
			context(27..=29),
			line(30),
			context(31..=33)
		);
		std::fs::write(repo.join("pull-91.diff"), diff).expect("fixture");
		let comments = serde_json::json!([
			{"id": 1, "path": "src/f.rs", "line": 30, "original_line": 30, "side": "RIGHT", "body": "why y?"},
			{"id": 2, "path": "src/f.rs", "line": 30, "side": "RIGHT", "in_reply_to_id": 1, "body": "because"},
			{"id": 3, "path": "src/f.rs", "line": null, "original_line": 12, "side": "RIGHT", "body": "**long** gone\n\nas it was",
				"diff_hunk": "@@ -10,2 +10,3 @@\n let a = 1;\n+let x31 = 31;\n+check_it_all();"},
			{"id": 4, "path": "src/f.rs", "line": null, "side": "RIGHT", "subject_type": "file", "body": "split it up"},
		]);
		std::fs::write(repo.join("review-comments-91.json"), comments.to_string()).expect("fixture");
		let target = Target::Pull {
			repo:   Repo::new("stencil-hq", "tern"),
			number: 91,
			tab:    PullTab::Files,
		};
		super::open(&mut app, target);
		settle(&mut app);

		let rows = texts(&app, ".ghf-space > *");
		let at = rows
			.iter()
			.position(|r| r.contains("let y = 0;"))
			.expect("the added line");
		assert!(rows[at + 1].contains("why y?") && rows[at + 1].contains("because"), "{rows:?}");
		assert!(rows[at + 2].contains(&line(31)), "{rows:?}");
		assert!(rows[at + 3].contains("long gone"), "under the line left above it: {rows:?}");
		assert!(!rows[at + 3].contains("as it was"), "folded: {rows:?}");
		let old = app.ui.query_all(".ghf-old").expect("selector");
		let [old] = old[..] else {
			panic!("one outdated thread")
		};
		let mid = center(&mut app, old);
		press(&mut app, PointerButton::Primary, mid, mid);
		assert!(texts(&app, ".ghf-space > *")[at + 3].contains("as it was"), "a press opens it");
		assert!(!rows.concat().contains("split it up"));
		assert!(texts(&app, ".ghf-body > :first-child")[0].contains("split it up"));

		let code = app.ui.query_all(".ghf-space .kd-t").expect("selector");
		let (from, to) = (app.ui.rect(code[0]).raw(), app.ui.rect(code[1]).raw());
		press(
			&mut app,
			PointerButton::Primary,
			(from.x + 1.0, from.center().y),
			(to.right() - 1.0, to.center().y),
		);
		assert_eq!(stencil_ui::input::selection_text(&app.ui), format!("{}\n{}", line(27), line(28)));

		let gap = app.ui.query_all(".ghf-space .kd-xb").expect("selector");
		let all = *gap.last().expect("the gap's Expand all");
		let at = center(&mut app, all);
		press(&mut app, PointerButton::Primary, at, at);
		settle(&mut app);
		let rows = texts(&app, ".ghf-space > *");
		assert!(rows[0].ends_with(&line(1)), "{rows:?}");
		assert!(rows.iter().any(|r| r.contains("27 unchanged")), "the rest of the file: {rows:?}");
		assert!(
			!app
				.ui
				.query_all(".ghf-space > :first-child .tk-keyword")
				.expect("selector")
				.is_empty(),
			"a revealed line is highlighted"
		);
	}

	#[test]
	fn github_links_open_in_one_github_block_unless_alt_or_turned_off() {
		let (mut app, _dir) = window();
		let term = app.session.focus_id().expect("a terminal");
		let click = |app: &mut Tern, url: &str, alt: bool| {
			let mods = Modifiers { alt, ..Modifiers::default() };
			crate::view::follow_link(app, term, url, mods, true, crate::view::LinkOrigin::InApp);
		};
		click(&mut app, "https://github.com/stencil-hq/tern/pull/91/files", false);
		let repo = Repo::new("stencil-hq", "tern");
		let pull = Target::Pull { repo: repo.clone(), number: 91, tab: PullTab::Files };
		assert_eq!(blocks(&app).iter().map(|b| &b.target).collect::<Vec<_>>(), [&pull]);
		// Another page from the terminal moves the same block along.
		click(&mut app, "http://www.github.com/stencil-hq/tern/issues/86", false);
		let issue = Target::Issue { repo, number: 86 };
		let open = blocks(&app);
		assert_eq!(open.len(), 1);
		assert_eq!((&open[0].target, open[0].back.as_slice()), (&issue, std::slice::from_ref(&pull)));
		// ⌥ opens the page as a web page, other github.com pages are web
		// pages, and the setting turns the blocks off.
		click(&mut app, "https://github.com/stencil-hq/tern/pull/7", true);
		click(&mut app, "https://github.com/stencil-hq/tern/blob/main/README.md", false);
		app.session.settings.github_links = false;
		click(&mut app, "https://github.com/stencil-hq/tern/pull/8", false);
		let open = blocks(&app);
		assert_eq!(open.len(), 1);
		assert_eq!(open[0].target, issue);
	}
}

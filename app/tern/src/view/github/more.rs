//! A pull request's or issue's own actions beside its title: Edit title
//! (the house's implicit field row, `menus::rename_github`), and ⋯ with
//! Convert to draft, Check out in a new tab and Copy link.

use std::path::PathBuf;

use stencil_i18n::tr;
use stencil_kit::MenuItem;
use stencil_ui::{Document, Event, NodeId, ui};
use tern_icons::Icon;

use super::Tern;
use crate::{
	github::{Act, Repo, Source, repo_at},
	session::{
		Launch,
		hosts::{host_of, on_this_machine},
	},
};

/// What the title's tools act on and offer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Tools {
	/// The repository.
	pub repo:      Repo,
	/// The pull request's or issue's number.
	pub number:    u64,
	/// A pull request (else an issue).
	pub pull:      bool,
	/// Its title now.
	pub title:     String,
	/// Its page.
	pub url:       String,
	/// The viewer may retitle it (triage access, or it is theirs).
	pub edit:      bool,
	/// The viewer may turn it into a draft (an open pull request they may
	/// write to or wrote).
	pub draftable: bool,
}

/// Draws the title's tools for GitHub block `id` into `host`.
pub(super) fn sync(app: &mut Tern, id: u64, host: NodeId, tools: &Tools) {
	let (edit, more) = (tools.clone(), tools.clone());
	ui!(retain &mut app.ui, host =>
		<div class="gh-pv-tools">
			<button class="icon-btn gh-tb-b" class:gone={!tools.edit} type="button"
				aria-label={tr!("github.more.edit_title")} title={tr!("github.more.edit_title")}
				on:click={move |doc: &mut Document, ev: &mut Event| {
					let (anchor, tools) = (ev.current, edit.clone());
					crate::view::defer(doc, move |app| retitle(app, anchor, &tools));
				}}><i:pen/></button>
			<button class="icon-btn gh-tb-b" type="button" aria-haspopup="menu"
				aria-label={tr!("github.more.more")} title={tr!("github.more.more")}
				on:click={move |doc: &mut Document, ev: &mut Event| {
					let (anchor, tools) = (ev.current, more.clone());
					crate::view::defer(doc, move |app| menu(app, id, anchor, &tools));
				}}><i:more/></button>
		</div>
	);
}

/// Opens the title field under the title row holding `anchor`.
fn retitle(app: &mut Tern, anchor: NodeId, tools: &Tools) {
	let row = app.ui.closest(anchor, ".gh-pv-top").unwrap_or(anchor);
	crate::view::menus::rename_github(
		app,
		row,
		&tools.title,
		tools.repo.clone(),
		tools.number,
		tools.pull,
	);
}

/// The ⋯ menu under `anchor`: Convert to draft (when the viewer may), Check
/// out in a new tab (a pull request, when GitHub block `id` was opened
/// from a checkout of its repository) and Copy link.
fn menu(app: &mut Tern, id: u64, anchor: NodeId, tools: &Tools) {
	let mut items = Vec::new();
	if tools.draftable {
		let (repo, number) = (tools.repo.clone(), tools.number);
		items.push(
			MenuItem::new(tr!("github.more.convert_to_draft"))
				.lead(Icon::PullRequestDraft)
				.on_click(move |doc| {
					let repo = repo.clone();
					crate::view::defer(doc, move |app| {
						super::act(app, Act::Draft { repo, number, draft: true });
					});
				}),
		);
	}
	if let Some(dir) = checkout(app, id, tools) {
		let number = tools.number;
		items.push(
			MenuItem::new(tr!("github.more.check_out"))
				.lead(Icon::Branch)
				.on_click(move |doc| {
					let dir = dir.clone();
					crate::view::defer(doc, move |app| {
						#[cfg(windows)]
						if on_this_machine(host_of(app.session.space))
							&& !crate::github::query::native_gh_installed()
							&& let Some((distro, linux_dir)) = crate::pathlink::wsl_share(&dir)
						{
							let num = number.to_string();
							let args =
								crate::github::query::wsl_gh_interactive_args(distro, &linux_dir, &[
									"pr", "checkout", &num,
								]);
							app.session
								.new_tab_program(Some(dir), String::from("wsl.exe"), args);
							app.render();
							return;
						}
						app.session.new_tab_with(Launch {
							cwd: Some(dir),
							command: Some(format!("gh pr checkout {number}")),
							..Launch::default()
						});
						app.render();
					});
				}),
		);
	}
	let url = tools.url.clone();
	items.push(
		MenuItem::new(tr!("github.more.copy_link"))
			.lead(Icon::Link)
			.on_click(move |doc| doc.copy(url.clone())),
	);
	crate::view::menus::toggle_below(app, anchor, items);
}

/// Where a pull request checks out: the folder GitHub block `id` was
/// opened from, when it is a checkout of the pull request's repository on
/// this machine and `gh` answers this window.
fn checkout(app: &Tern, id: u64, tools: &Tools) -> Option<PathBuf> {
	if !tools.pull || *app.github.source() != Source::Gh || !on_this_machine(host_of(id)) {
		return None;
	}
	let dir = &app.session.pane(id)?.dir.path;
	(repo_at(dir).as_ref() == Some(&tools.repo)).then(|| dir.clone())
}

//! The Branches page (files-browse-05 A), pushed from the branch pill: the
//! repository's refs from git-repo's snapshot, acted on with its
//! operations (Files only presents them).
//!
//! Branches as 56px rows, a dim prefix and a strong leaf (`feature/`
//! `lanes`); the current one bold with a check and `↑2 ↓0`. Remotes are rows
//! that push their own list; tags are chips (36px, a 44px hit area), the
//! newest tinted; stashes are rows. Swipe left on a branch shows Check out ·
//! Delete (a stash: Apply · Drop); holding one adds Merge into… and Rebase
//! onto… (the desktop's ref drag). A tap shows its commits in the git
//! block. Filter and New Branch sit in the thumb zone.

use std::{fmt::Write as _, rc::Rc};

use stencil_git::{model::Branch, ops::Op, repos::Place};
use stencil_ui::{Document, NodeId, RetainedComponent, Tag, ui};
use tern_icons::Icon;

use super::{
	Over,
	gesture::{self, Target},
	rows::{ListRowProps, RowIcon, RowSub, RowTitle, RowTrail},
};
use crate::view::{
	Tern,
	git::{self, Origin, dialog::Form},
	phone_sheet::{self, Spec},
	touch::{self, Haptic},
};

/// Whether `name` matches the filter `q` (lowercased).
fn matches(name: &str, q: &str) -> bool {
	q.is_empty() || stencil_i18n::search_key(name).contains(q)
}

/// One titled group of rows in [`BranchesView`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RefSection {
	pub title: String,
	pub rows:  Vec<ListRowProps>,
}

/// Declarative props for the Branches view.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct BranchesView {
	pub sections: Vec<RefSection>,
	pub tags:     Vec<String>,
	pub stashes:  Vec<ListRowProps>,
	pub hint:     Option<String>,
}

/// Declarative props for one `.fb-tag` chip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TagChipProps {
	pub name: String,
	pub new:  bool,
}

/// Retained tag chip in the Branches view.
pub(super) struct PhoneTag;

impl RetainedComponent for PhoneTag {
	type Action = std::convert::Infallible;
	type Props<'a> = TagChipProps;
	type State = Option<TagChipProps>;

	fn mount(
		doc: &mut Document,
		parent: NodeId,
		props: TagChipProps,
	) -> (NodeId, Option<TagChipProps>) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		gesture::bind_doc(doc, root);
		Self::render_chip(doc, root, &props);
		(root, Some(props))
	}

	fn patch(
		doc: &mut Document,
		root: NodeId,
		state: &mut Option<TagChipProps>,
		props: TagChipProps,
	) {
		if state.as_ref() != Some(&props) {
			Self::render_chip(doc, root, &props);
			*state = Some(props);
		}
	}
}

impl PhoneTag {
	fn render_chip(doc: &mut Document, root: NodeId, props: &TagChipProps) {
		doc.set_state(root, Target::Tag(props.name.clone()));
		let label = stencil_i18n::tr!(
			"files_carly.files_phone_branches.tag_tag",
			tag = stencil_i18n::Arg::display(&props.name)
		);
		ui!(patch doc, root =>
			<div class="fb-tag tp-press" class:new={props.new}
				role="listitem" tabindex="0" aria-label={label}>
				<span class="fb-tag-c"><i:tag/><span>{props.name.as_str()}</span></span>
			</div>
		);
	}
}

/// Builds the Branches view model.
pub(super) fn view(app: &Tern, repo: Option<&Place>) -> BranchesView {
	let Some(place) = repo else {
		return BranchesView::default();
	};
	let Some(r) = app.session.repos.get(place) else {
		return BranchesView::default();
	};
	let snap = &r.snap;
	let q = stencil_i18n::search_key(&app.tree.phone.refs_q);
	let branches = &snap.branches;
	let remotes = &snap.remotes;
	let mut tags: Vec<String> = snap
		.tags
		.iter()
		.map(|t| t.name.clone())
		.filter(|t| matches(t, &q))
		.collect();
	tags.sort_by_key(|t| std::cmp::Reverse(natural(t)));
	let extra = snap.worktrees.len() + snap.submodules.len();
	if let Over::Branches(Some(remote)) = &app.tree.phone.over {
		let rows: Vec<ListRowProps> = branches
			.iter()
			.filter(|b| b.remote.as_deref() == Some(remote.as_str()) && matches(&b.name, &q))
			.map(branch_row_props)
			.collect();
		return BranchesView {
			sections: vec![RefSection { title: remote.clone(), rows }],
			tags:     Vec::new(),
			stashes:  Vec::new(),
			hint:     None,
		};
	}
	let mut sections = Vec::new();
	let local_rows: Vec<ListRowProps> = branches
		.iter()
		.filter(|b| b.remote.is_none() && matches(&b.name, &q))
		.map(branch_row_props)
		.collect();
	sections.push(RefSection {
		title: stencil_i18n::tr!("files_carly.files_phone_branches.branches").into_owned(),
		rows:  local_rows,
	});
	let remote_rows: Vec<ListRowProps> = remotes
		.iter()
		.map(|r| &r.name)
		.filter(|r| matches(r, &q) || q.is_empty())
		.map(|remote| {
			let mine: Vec<&Branch> = branches
				.iter()
				.filter(|b| b.remote.as_deref() == Some(remote.as_str()))
				.collect();
			let sub = mine
				.iter()
				.take(3)
				.map(|b| b.short().to_owned())
				.collect::<Vec<_>>()
				.join(" · ");
			ListRowProps {
				target:     Target::RemoteList(remote.clone()),
				aria_label: format!("{remote}, {} branches", mine.len()),
				data_name:  None,
				classes:    Vec::new(),
				picked:     None,
				icon:       RowIcon::Remote,
				title:      RowTitle::Plain(remote.clone()),
				sub:        RowSub::Text(sub),
				trail:      RowTrail { chev: true, ..RowTrail::default() },
			}
		})
		.collect();
	if !remote_rows.is_empty() {
		sections.push(RefSection {
			title: stencil_i18n::tr!("files_carly.files_phone_branches.remotes").into_owned(),
			rows:  remote_rows,
		});
	}
	let stashes: Vec<ListRowProps> = snap
		.stashes
		.iter()
		.filter(|s| matches(&s.message, &q))
		.map(|s| {
			let i = s.index;
			let (sub, title) = s
				.message
				.split_once(": ")
				.map_or((String::new(), s.message.clone()), |(a, b)| (a.to_owned(), b.to_owned()));
			let sub = if sub.is_empty() {
				format!("stash@{{{i}}}")
			} else {
				format!("stash@{{{i}}} · {}", sub.to_lowercase())
			};
			ListRowProps {
				target:     Target::Stash(i),
				aria_label: stencil_i18n::tr!(
					"files_carly.files_phone_branches.stash_i_title",
					i = stencil_i18n::Arg::display(&i),
					title = stencil_i18n::Arg::display(&title)
				),
				data_name:  None,
				classes:    Vec::new(),
				picked:     None,
				icon:       RowIcon::Stash,
				title:      RowTitle::Plain(title),
				sub:        RowSub::Text(sub),
				trail:      RowTrail::default(),
			}
		})
		.collect();
	let hint = (extra == 0 && q.is_empty()).then(|| {
		stencil_i18n::tr!("files_carly.files_phone_branches.no_worktrees_or_submodules").into_owned()
	});
	BranchesView { sections, tags, stashes, hint }
}

/// A name's version-like order key (`v0.10.0` after `v0.9.0`).
fn natural(name: &str) -> Vec<(u64, String)> {
	let mut out = Vec::new();
	let mut num = String::new();
	let mut text = String::new();
	for c in name.chars() {
		if c.is_ascii_digit() {
			if !text.is_empty() {
				out.push((0, std::mem::take(&mut text)));
			}
			num.push(c);
		} else {
			if !num.is_empty() {
				out.push((num.parse().unwrap_or(0), String::new()));
				num.clear();
			}
			text.push(c);
		}
	}
	if !num.is_empty() {
		out.push((num.parse().unwrap_or(0), String::new()));
	}
	if !text.is_empty() {
		out.push((0, text));
	}
	out
}

/// A branch's row props: a dim prefix and a strong leaf, its upstream and how
/// far apart they are; the current one bold with a check.
fn branch_row_props(b: &Branch) -> ListRowProps {
	let target = match &b.remote {
		Some(_) => Target::Remote(b.name.clone()),
		None => Target::Branch { name: b.name.clone(), current: b.current },
	};
	let short = b.short().to_owned();
	let (prefix, leaf) = short
		.rsplit_once('/')
		.map_or((String::new(), short.clone()), |(p, l)| (format!("{p}/"), l.to_owned()));
	let sub = match (&b.upstream, b.gone) {
		(Some(up), true) => stencil_i18n::tr!(
			"files_carly.files_phone_branches.up_gone",
			up = stencil_i18n::Arg::display(&up)
		),
		(Some(up), false) => up.clone(),
		(None, _) if b.remote.is_some() => b.name.clone(),
		(None, _) => String::from("no upstream"),
	};
	let mut label = short;
	if b.current {
		label.push_str(", current");
	}
	if b.ahead > 0 {
		let _ = write!(label, ", {} ahead", b.ahead);
	}
	if b.behind > 0 {
		let _ = write!(label, ", {} behind", b.behind);
	}
	ListRowProps {
		target,
		aria_label: label,
		data_name: None,
		classes: if b.current { vec!["cur"] } else { Vec::new() },
		picked: None,
		icon: RowIcon::Branch { current: b.current },
		title: RowTitle::Prefix { prefix, leaf },
		sub: RowSub::Text(sub),
		trail: RowTrail {
			abn: (b.ahead > 0 || b.behind > 0).then_some((b.ahead, b.behind)),
			..RowTrail::default()
		},
	}
}

/// The repository as an action's origin.
fn origin(app: &mut Tern) -> Option<Origin> {
	super::repo(app).map(Origin::repo)
}

/// New Branch: git-repo's dialog, at HEAD and checked out.
pub(super) fn new_branch(app: &mut Tern) {
	if let Some(o) = origin(app) {
		git::dialog::open(app, &o, Form::CreateBranch { at: None });
	}
}

/// Checks `name` out (a success tick; the check draws on its row).
pub fn checkout(app: &mut Tern, name: &str) {
	if let Some(o) = origin(app) {
		git::run(app, &o, Op::Checkout(name.to_owned()));
		touch::haptic(app, Haptic::Success);
		app.render();
	}
}

/// Asks before deleting branch `name`, naming what isn't on its upstream.
pub fn confirm_delete(app: &mut Tern, name: &str) {
	let Some(o) = origin(app) else {
		return;
	};
	let b = app.session.repos.get(&o.root).and_then(|r| {
		r.snap
			.branches
			.iter()
			.find(|b| b.name == name && b.remote.is_none())
			.cloned()
	});
	let body = match &b {
		Some(b) if b.upstream.is_some() && b.ahead > 0 => format!(
			"{} on it {} not on {}: deleting the branch loses {}.",
			super::rows::count(b.ahead as usize, "commit", "commits"),
			if b.ahead == 1 { "is" } else { "are" },
			b.upstream.as_deref().unwrap_or_default(),
			if b.ahead == 1 { "it" } else { "them" },
		),
		Some(b) if b.upstream.is_some() => {
			format!("Everything on it is on {}.", b.upstream.as_deref().unwrap_or_default())
		},
		_ => stencil_i18n::tr!(
			"files_carly.files_phone_branches.it_has_no_upstream_commits_only_on_it_can_be_lost"
		)
		.into_owned(),
	};
	let name = name.to_owned();
	confirm(
		app,
		stencil_i18n::tr!(
			"files_carly.files_phone_branches.delete_branch_name",
			name = stencil_i18n::Arg::display(&name)
		),
		body,
		stencil_i18n::tr!(
			"files_carly.files_phone_branches.delete_name",
			name = stencil_i18n::Arg::display(&name)
		),
		move |app| {
			git::run(app, &o, Op::DeleteBranches(vec![name.clone()]));
		},
	);
}

/// The small destructive confirm: `title`, `body`, one red row `action`
/// (a warning tick as it asks).
fn confirm(
	app: &mut Tern,
	title: String,
	body: String,
	action: String,
	run: impl Fn(&mut Tern) + 'static,
) {
	let spec = Spec::new(title)
		.confirm()
		.class("fb-confirm")
		.skins(&[super::super::FILES]);
	let run = Rc::new(run);
	phone_sheet::open(app, spec, move |app: &mut Tern, parts| {
		let ui = &mut app.ui;
		ui!(retain ui, parts.page => <p class="fb-cf-body">{body.clone()}</p>);
		let group = phone_sheet::group(
			ui,
			parts.foot,
			&stencil_i18n::tr!("files_carly.files_phone_branches.confirm"),
		);
		let run = run.clone();
		phone_sheet::Row::new(action)
			.icon(Icon::Trash)
			.destructive()
			.on_click(move |doc| {
				let run = run.clone();
				crate::view::defer(doc, move |app| {
					phone_sheet::close(app);
					run(app);
					app.render();
				});
			})
			.mount(ui, group);
	});
	touch::haptic(app, Haptic::Warning);
}

/// Applies stash `i`.
pub fn stash_apply(app: &mut Tern, i: usize) {
	if let Some(o) = origin(app) {
		git::run(app, &o, Op::StashApply(i));
		touch::haptic(app, Haptic::Success);
		app.render();
	}
}

/// Asks before dropping stash `i`.
pub fn stash_drop(app: &mut Tern, i: usize) {
	let Some(o) = origin(app) else {
		return;
	};
	confirm(
		app,
		format!("Drop stash@{{{i}}}?"),
		stencil_i18n::tr!("files_carly.files_phone_branches.its_changes_go_with_it").into_owned(),
		stencil_i18n::tr!("files_carly.files_phone_branches.drop_stash").into_owned(),
		move |app| git::run(app, &o, Op::StashDrop(i)),
	);
}

/// Shows the commits of ref `name` in the git block (its tip selected).
pub fn show_commits(app: &mut Tern, name: &str) {
	let Some(root) = super::repo(app) else {
		return;
	};
	let target = app.session.repos.get(&root).and_then(|r| {
		let s = &r.snap;
		s.branches
			.iter()
			.find(|b| b.name == name)
			.map(|b| b.target.clone())
			.or_else(|| {
				s.tags
					.iter()
					.find(|t| t.name == name)
					.map(|t| t.target.clone())
			})
	});
	select(app, root, target);
}

/// Shows stash `i`'s commit in the git block.
pub fn show_stash(app: &mut Tern, i: usize) {
	let Some(root) = super::repo(app) else {
		return;
	};
	let target = app.session.repos.get(&root).and_then(|r| {
		r.snap
			.stashes
			.iter()
			.find(|s| s.index == i)
			.map(|s| s.target.clone())
	});
	select(app, root, target);
}

/// Opens a git block on `root` with `commit` selected; the page goes with
/// the pane it covered.
fn select(app: &mut Tern, root: Place, commit: Option<stencil_git::model::Oid>) {
	let Some(id) = git::reveal(app, &root) else {
		return;
	};
	super::close(app);
	if let Some(commit) = commit {
		app.session
			.repos
			.with(&root, |repo, _| repo.select_commit(&commit, false, false));
	}
	app.session.focus(id);
	app.render();
}

/// One long-press menu row of a ref: label, icon, tone and action.
type LiftItem = (String, Icon, bool, Rc<dyn Fn(&mut Tern)>);

/// The long-press menu of a ref.
pub fn lift_items(app: &Tern, target: &Target) -> Vec<LiftItem> {
	let current = app
		.session
		.files
		.root()
		.and_then(|r| r.summary.as_ref())
		.and_then(|s| s.branch.clone())
		.unwrap_or_else(|| String::from("HEAD"));
	let mut v: Vec<LiftItem> = Vec::new();
	match target {
		Target::Branch { name, current: false } | Target::Remote(name) => {
			let (a, b, c, d) = (name.clone(), name.clone(), name.clone(), name.clone());
			v.push((
				stencil_i18n::tr!("files_carly.files_phone_branches.check_out").into_owned(),
				Icon::Branch,
				false,
				Rc::new(move |app| checkout(app, &a)),
			));
			v.push((
				stencil_i18n::tr!(
					"files_carly.files_phone_branches.merge_into_current",
					current = stencil_i18n::Arg::display(&current)
				),
				Icon::Merge,
				false,
				Rc::new(move |app| {
					if let Some(o) = origin(app) {
						git::run(app, &o, Op::Merge(b.clone()));
						app.render();
					}
				}),
			));
			v.push((
				stencil_i18n::tr!(
					"files_carly.files_phone_branches.rebase_current_onto",
					current = stencil_i18n::Arg::display(&current)
				),
				Icon::Rebase,
				false,
				Rc::new(move |app| {
					if let Some(o) = origin(app) {
						git::run(app, &o, Op::Rebase(c.clone()));
						app.render();
					}
				}),
			));
			v.push((
				stencil_i18n::tr!("files_carly.files_phone_branches.show_commits").into_owned(),
				Icon::History,
				false,
				Rc::new({
					let n = name.clone();
					move |app| show_commits(app, &n)
				}),
			));
			if matches!(target, Target::Branch { .. }) {
				v.push((
					stencil_i18n::tr!("files_carly.files_phone_branches.delete").into_owned(),
					Icon::Trash,
					true,
					Rc::new(move |app| confirm_delete(app, &d)),
				));
			}
		},
		Target::Branch { name, current: true } => {
			let n = name.clone();
			v.push((
				stencil_i18n::tr!("files_carly.files_phone_branches.show_commits").into_owned(),
				Icon::History,
				false,
				Rc::new(move |app| show_commits(app, &n)),
			));
		},
		Target::Tag(name) => {
			let (a, b) = (name.clone(), name.clone());
			v.push((
				stencil_i18n::tr!("files_carly.files_phone_branches.show_commits").into_owned(),
				Icon::History,
				false,
				Rc::new(move |app| show_commits(app, &a)),
			));
			v.push((
				stencil_i18n::tr!("files_carly.files_phone_branches.delete_tag").into_owned(),
				Icon::Trash,
				true,
				Rc::new(move |app| {
					let Some(o) = origin(app) else {
						return;
					};
					let n = b.clone();
					confirm(
						app,
						stencil_i18n::tr!(
							"files_carly.files_phone_branches.delete_tag_n",
							n = n.as_str()
						),
						stencil_i18n::tr!(
							"files_carly.files_phone_branches.\
							 only_this_repository_s_tag_goes_a_pushed_tag_stays_on_i"
						)
						.into_owned(),
						stencil_i18n::tr!("files_carly.files_phone_branches.delete_n", n = n.as_str()),
						move |app| git::run(app, &o, Op::DeleteTag(n.clone())),
					);
				}),
			));
		},
		Target::Stash(i) => {
			let i = *i;
			v.push((
				stencil_i18n::tr!("files_carly.files_phone_branches.apply").into_owned(),
				Icon::Stash,
				false,
				Rc::new(move |app| stash_apply(app, i)),
			));
			v.push((
				stencil_i18n::tr!("files_carly.files_phone_branches.pop").into_owned(),
				Icon::Stash,
				false,
				Rc::new(move |app| {
					if let Some(o) = origin(app) {
						git::run(app, &o, Op::StashPop(i));
						touch::haptic(app, Haptic::Success);
						app.render();
					}
				}),
			));
			v.push((
				stencil_i18n::tr!("files_carly.files_phone_branches.show_changes").into_owned(),
				Icon::Diff,
				false,
				Rc::new(move |app| show_stash(app, i)),
			));
			v.push((
				stencil_i18n::tr!("files_carly.files_phone_branches.drop").into_owned(),
				Icon::Trash,
				true,
				Rc::new(move |app| stash_drop(app, i)),
			));
		},
		Target::RemoteList(remote) => {
			let r = remote.clone();
			v.push((
				stencil_i18n::tr!(
					"files_carly.files_phone_branches.show_remote_s_branches",
					remote = stencil_i18n::Arg::display(&remote)
				),
				Icon::Globe,
				false,
				Rc::new(move |app| {
					super::push_over(app, Over::Branches(Some(r.clone())));
				}),
			));
		},
		Target::Entry { .. } | Target::Change { .. } => {},
	}
	v
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn versions_order_by_their_numbers() {
		let mut tags = vec!["v0.9.0", "v0.10.0", "v0.2.0"];
		tags.sort_by_key(|t| std::cmp::Reverse(natural(t)));
		assert_eq!(tags, ["v0.10.0", "v0.9.0", "v0.2.0"]);
	}
}

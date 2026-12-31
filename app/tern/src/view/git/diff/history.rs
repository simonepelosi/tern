//! History mode's commit list: the commits touching the file, newest
//! first, virtualized like the rows; picking one shows its change.

use std::{rc::Rc, time::Duration};

use stencil_git::{
	model::{Change, Commit, short},
	repo::OpenMode,
};
use stencil_i18n::tr;
use stencil_ui::{Document, Event, Items, NodeId, ScrollBehavior, Tag, css::Length, ui};
use tern_icons::Icon;

use super::{nodes, open, split, surface};
use crate::view::{
	Tern,
	git::{
		self,
		avatar::AuthorAvatar,
		code, fmt,
		peek::{self, HoverCommit},
	},
};

#[derive(Clone)]
struct PickHistoryCommit(u64, String);

#[derive(Clone)]
struct ViewOnGraph(u64, String);

/// Marker attached to a history row slot once its SHA badge has armed a
/// hover popover/timer so `unmount` skips deferring `peek::close_detached`
/// for unhovered rows.
struct HoverArmed;

/// Patches the history header with the title and a `View <sha> on graph`
/// button when a commit is picked.
fn patch_head(doc: &mut Document, head: NodeId, id: u64, picked: Option<&str>) {
	ui!(patch doc, head =>
		<div class="kd-hist-h">
			<span class="kd-hist-t">{tr!("git.diff.history")}</span>
			if let Some(sha) = picked {
				<button class="kd-hist-jump" on:click={ViewOnGraph(id, sha.to_owned())}>
					<i:commit/>
					<span>{tr!("git.diff.view_on_graph", sha = short(sha))}</span>
				</button>
			}
		</div>
	);
}

/// The virtual rows and their callbacks belong to one commit list. Replacing
/// its source retires that slot, including any rows held outside the window.
fn patch_list(
	doc: &mut Document,
	scroll: NodeId,
	shown: Shown,
	end_sentinel: bool,
) -> Option<NodeId> {
	let source = match shown {
		Shown::List(key) => Some(key),
		Shown::Skeleton | Shown::Nothing => None,
	};
	let mut list = None;
	ui!(patch doc, scroll =>
		<div class="kd-hscr">
			for key in source.into_iter(), key = key {
				<div ref={&mut list} class="kd-hlist"/>
			}
			if end_sentinel {
				<div class="kd-hend">{tr!("git.diff.end_of_history")}</div>
			}
			if shown == Shown::Skeleton {
				<div class="kd-hlist">
					for i in 0..8_u16, key = i {
						<div class="kd-hr sk" style:animation-delay={Duration::from_millis(u64::from(i) * 60)}>
							<span class="av"/>
							<span class="l">
								<span style:width={Length::Percent(f32::from(50 + (i * 17) % 40))}/>
								<span/>
							</span>
						</div>
					}
				</div>
			}
		</div>
	);
	list
}

/// Height of one commit row (px).
const ROW_H: f32 = 48.0;

/// What the history list shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Shown {
	/// Nothing built yet.
	#[default]
	Nothing,
	/// The loading skeleton.
	Skeleton,
	/// This commit list (by pointer).
	List(usize),
}

/// History list state.
#[derive(Default)]
pub struct History {
	/// What the list shows.
	shown:    Shown,
	/// The virtual list while commits are available.
	list:     Option<NodeId>,
	/// The commits.
	commits:  Option<Rc<Vec<Commit>>>,
	/// Per-commit file change kinds, parallel to `commits`.
	changes:  Rc<Vec<Option<Change>>>,
	/// Whether older commits remain beyond `commits`.
	has_more: bool,
	/// The list is showing (History mode).
	on:       bool,
	/// The picked commit the mounted rows show.
	picked:   Option<String>,
	/// Whether the header action listener has been installed.
	wired:    bool,
}

/// Hides block `id`'s list and drops its rows.
pub fn reset(app: &mut Tern, id: u64) {
	let Some(list) = (|| {
		let (ui, diff) = split(app, id)?;
		let wired = diff.history.wired;
		diff.history = History { wired, ..History::default() };
		ui.remove_class(diff.n.body(ui), "hist");
		let head = diff.n.history_head(ui);
		patch_head(ui, head, id, None);
		let list = diff.n.history(ui);
		patch_list(ui, list, Shown::Nothing, false);
		Some(list)
	})() else {
		return;
	};
	peek::close_if_detached_or_under(app, Some(list));
}

/// Shows block `id`'s list in History mode and rebuilds it when the
/// commits changed.
pub fn sync(app: &mut Tern, id: u64) {
	let Some(n) = nodes(app, id) else {
		return;
	};
	let (on, commits, changes, has_more, picked) = open(app, id).map_or_default(|o| {
		(
			o.mode == OpenMode::History,
			o.history.clone(),
			Rc::clone(&o.history_changes),
			o.history_more,
			o.picked.clone(),
		)
	});
	let mut closed_list = None;
	{
		let Some((ui, diff)) = split(app, id) else {
			return;
		};
		let h = &mut diff.history;
		if !h.wired {
			h.wired = true;
			let head = n.history_head(ui);
			ui.on_action::<ViewOnGraph>(head, |doc, act| {
				let id = act.0;
				let sha = act.1.clone();
				crate::view::defer(doc, move |app| {
					super::jump_to_commit(app, id, &sha);
				});
				true
			});
		}
		if on != h.on {
			h.on = on;
			ui.toggle_class(n.body(ui), "hist", on);
			if !on {
				closed_list = Some(n.history(ui));
			}
		}
	}
	if let Some(list) = closed_list {
		peek::close_if_detached_or_under(app, Some(list));
		return;
	}
	if !on {
		return;
	}
	let Some((ui, diff)) = split(app, id) else {
		return;
	};
	let head = n.history_head(ui);
	let h = &mut diff.history;
	let key = commits
		.as_ref()
		.map_or(Shown::Skeleton, |c| Shown::List(Rc::as_ptr(c).addr()));
	if h.shown != key {
		h.shown = key;
		h.commits.clone_from(&commits);
		h.changes = changes;
		h.has_more = has_more;
		h.picked.clone_from(&picked);
		patch_head(ui, head, id, picked.as_deref());
		let end_sentinel = !has_more && commits.as_ref().is_some_and(|c| !c.is_empty());
		let scroller = n.history(ui);
		h.list = patch_list(ui, scroller, key, end_sentinel);
		let (Some(list), Some(commits)) = (h.list, &commits) else {
			return;
		};
		ui.on_action::<PickHistoryCommit>(list, |doc, act| {
			let id = act.0;
			let commit = act.1.clone();
			crate::view::defer(doc, move |app| {
				peek::close_hover(app);
				git::with_repo(app, id, |repo, _| repo.pick_history(&commit));
				app.render();
			});
			true
		});
		ui.style(list).var("--kd-hrow", Length::Px(ROW_H));
		ui.set_uniform_items_css(list, stencil_ui::ItemSelection::Widget, commits.len(), ROW_H);
		ui.set_items(list, Items {
			mount:   Box::new(move |doc, i| mount_row(doc, id, i)),
			unmount: Box::new(|doc, _, el| {
				let had_hover = doc.take_state::<HoverArmed>(el).is_some();
				doc.remove(el);
				if had_hover {
					crate::view::defer_tracked(doc, peek::close_detached);
				}
			}),
		});
		ui.scroll_to(scroller, 0.0, 0.0, ScrollBehavior::Instant);
	} else if h.picked != picked {
		h.picked.clone_from(&picked);
		patch_head(ui, head, id, picked.as_deref());
		let (Some(list), Some(commits)) = (h.list, &h.commits) else {
			return;
		};
		for i in ui.mounted_items(list).chain(ui.held_items(list)) {
			let (Some(el), Some(c)) = (ui.item_element(list, i), commits.get(i)) else {
				continue;
			};
			if let Some(&button) = ui.children(el).first() {
				ui.toggle_class(button, "on", picked.as_deref() == Some(c.id.as_str()));
			}
		}
		if let Some(idx) = picked
			.as_deref()
			.and_then(|sha| commits.iter().position(|c| c.id == sha))
		{
			let scroller = n.history(ui);
			let z = ui.zoom_of(scroller);
			#[expect(clippy::cast_precision_loss, reason = "history list index fits f32")]
			let top = z.window((idx as f32).mul_add(ROW_H, 4.0));
			let bottom = top + z.window(ROW_H);
			let scroll_y = ui.node(scroller).scroll.y;
			let view_h = ui.client_size(scroller).h;
			if view_h > 0.0 {
				if top < scroll_y {
					ui.scroll_to(scroller, 0.0, top, ScrollBehavior::Instant);
				} else if bottom > scroll_y + view_h {
					ui.scroll_to(scroller, 0.0, bottom - view_h, ScrollBehavior::Instant);
				}
			}
		}
	}
}

/// Keeps block `id`'s row stride in step with the list's zoom.
pub fn refit(app: &mut Tern, id: u64) {
	let Some(diff) = surface(app, id) else {
		return;
	};
	if diff.history.on
		&& let (Some(list), Some(commits)) = (diff.history.list, &diff.history.commits)
	{
		let len = commits.len();
		app.ui
			.set_uniform_items_css(list, stencil_ui::ItemSelection::Widget, len, ROW_H);
	}
}

/// Builds the (detached) row slot of commit `idx` in block `id`'s list and
/// fills it asynchronously with repository/avatar state.
fn mount_row(doc: &mut Document, id: u64, idx: usize) -> NodeId {
	let node = doc.create(Tag::Div);
	doc.add_class(node, "kd-hs");
	crate::view::defer(doc, move |app| {
		if app.ui.contains(node) {
			fill_row(app, id, node, idx);
		}
	});
	node
}

/// Fills commit row `idx` of block `id`'s list inside `node`.
fn fill_row(app: &mut Tern, id: u64, node: NodeId, idx: usize) {
	let Some(h) = surface(app, id).map(|d| &d.history) else {
		return;
	};
	let commits = h.commits.clone();
	let change = h.changes.get(idx).copied().flatten();
	let Some(c) = commits.as_ref().and_then(|l| l.get(idx)) else {
		return;
	};
	let on = h.picked.as_deref() == Some(c.id.as_str());
	let now = fmt::now();
	app.git.avatars.request(&app.session.repos, &c.email);
	let images = app.git.avatars.images();
	let st_class = change.map(|ch| format!("kd-hr-st {}", ch.as_str()));
	let hover = HoverCommit::from_commit(c);
	ui!(patch &mut app.ui, node =>
		<div class="kd-hs">
			<button class="kd-hr" class:on={on}
				on:click={PickHistoryCommit(id, c.id.clone())}>
				if let (Some(ch), Some(cls)) = (change, st_class) {
					<span class={cls} title={ch.label()}>{ch.marker()}</span>
				}
				<span class="kd-hr-av">
					<AuthorAvatar name={&c.author} email={&c.email} class="sm" images={images}/>
				</span>
				<span class="kd-hr-t">
					<code::Subject props={("s", c.subject.as_str())}/>
					<span class="m">{&c.author}<span class="dot">"·"</span>{fmt::short_date(c.time, now)}</span>
				</span>
				<span class="kd-hr-sha"
					on:pointerenter={{
						let hover = hover.clone();
						move |doc: &mut Document, ev: &mut Event| {
							let anchor = ev.current;
							let hover = hover.clone();
							doc.set_state(node, HoverArmed);
							crate::view::defer(doc, move |app| peek::hover_commit(app, anchor, hover));
						}
					}}
					on:pointerleave={|doc: &mut Document, ev: &mut Event| {
						let anchor = ev.current;
						crate::view::defer(doc, move |app| peek::leave_hover(app, anchor));
					}}>{short(&c.id)}</span>
			</button>
		</div>
	);
}

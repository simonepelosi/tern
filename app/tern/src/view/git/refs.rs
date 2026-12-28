//! The Files pane's Refs tab: every ref kind of the followed repository
//! ([`super::focused_root`]) at once, as a dense digest.
//!
//! Under the filter (`/` while the tab has focus, matching across every
//! kind, chips too), each kind is a section (kit `NavGroup`: label,
//! count, hover action; a click on its title folds it, persisted per kind;
//! a filter unfolds the sections with hits): branches as a folder tree of
//! 24px rows (the checked-out one bold with a check, ahead/behind beside it),
//! remotes as one row per remote with its branches beneath in a sub-list
//! capped at 5½ rows that scrolls inside behind a fade, tags as a chip cloud
//! (the newest tinted), stashes as rows with their age, worktrees (linked ones,
//! then the repository's ovnfs checkouts, each with its branch and count of
//! changes) and submodules as rows.
//! Kinds with nothing to list fold into one dim line. Changes are not here:
//! the graph's working-tree row opens the Changes tab.
//!
//! Branches, each remote's branches and tags show [`PAGE`] refs at a time,
//! then a `+N more` row (a chip among the tags) that shows the next page,
//! so a repository with tens of thousands of refs builds a few hundred
//! rows; the filter reaches the rest.
//!
//! The foot holds an in-progress-operation card and the branch footer
//! (head, ahead/behind, upstream and commit count under a hairline).
//!
//! Rows and chips: click jumps to the ref's commit in a git block on the
//! repository ([`super::reveal`]), double-click checks it out, right-click
//! (or ⌃-click) opens its menu (a branch folder's deletes the branches under
//! it, [`menus::branch_folder`]), branches and tags drag onto each other
//! ([`super::refdrag`]); ↑↓ move between them, ⏎ activates. The list is
//! one Tab stop (the row last focused); Esc in the filter clears it, then
//! goes back to that row. Ref identities keep focus across reordering.

use std::{cmp::Ordering, ffi::OsString, path::PathBuf, rc::Rc};

use stencil_git::{
	model::{Branch, Head, Oid, OperationKind, SubmoduleState, WorktreeKind, short},
	ops::Op,
	repos::Place,
};
use stencil_hash::{HashMap, HashSet};
use stencil_i18n::tr;
use stencil_kit::{
	DotState, NavGroup, NavGroupAction, NavGroupHandle, Selection, StatusDot, TreeDriver, TreeNav,
	TreeNavAction, TreeNavRow, TreeNodes, TreeSelectMode,
};
use stencil_ui::{
	Document, EventKind, Key, NodeId, PointerButton, ScrollBlock, Tag, css::Keyword, ui,
};
use stencil_window::grammar::Grammar;
use tern_icons::Icon;

use super::{
	Origin,
	dialog::Form,
	fmt,
	fold::{Keys, Probe},
	menus,
	menus::RefTarget,
	refdrag,
};
use crate::{filetree::FilesTab, view::Tern};

/// Remote branches a remote's sub-list shows before it scrolls.
const SUB_ROWS: usize = 5;

/// Rows (tag chips) a list shows before its `+N more` row, and how many
/// more each click on it shows.
pub(super) const PAGE: usize = 200;

/// A kind of ref: one section of the digest, named in world commands
/// (`git refs fold tags`) by its key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Grammar)]
pub enum Kind {
	/// Local branches (a folder tree on `/`).
	#[op("branches")]
	Branches,
	/// Remotes with their remote-tracking branches.
	#[op("remotes")]
	Remotes,
	/// Tags.
	#[op("tags")]
	Tags,
	/// Stash entries.
	#[op("stashes")]
	Stashes,
	/// Linked worktrees and ovnfs checkouts.
	#[op("worktrees")]
	Worktrees,
	/// Submodules.
	#[op("submodules")]
	Submodules,
}

impl Kind {
	/// Every kind in digest order.
	pub const ALL: [Self; 6] =
		[Self::Branches, Self::Remotes, Self::Tags, Self::Stashes, Self::Worktrees, Self::Submodules];

	/// The persisted key (`branches`, …).
	pub const fn key(self) -> &'static str {
		match self {
			Self::Branches => "branches",
			Self::Remotes => "remotes",
			Self::Tags => "tags",
			Self::Stashes => "stashes",
			Self::Worktrees => "worktrees",
			Self::Submodules => "submodules",
		}
	}

	/// Section title.
	fn label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Branches => tr!("git.refs.branches"),
			Self::Remotes => tr!("git.refs.remotes"),
			Self::Tags => tr!("git.refs.tags"),
			Self::Stashes => tr!("git.refs.stashes"),
			Self::Worktrees => tr!("git.refs.worktrees"),
			Self::Submodules => tr!("git.refs.submodules"),
		}
	}

	/// The header action: icon, label, title.
	fn action(
		self,
	) -> Option<(Icon, std::borrow::Cow<'static, str>, std::borrow::Cow<'static, str>)> {
		match self {
			Self::Branches => {
				Some((Icon::Plus, tr!("git.refs.new_branch"), tr!("git.refs.new_branch")))
			},
			Self::Remotes => {
				Some((Icon::Plus, tr!("git.refs.add_remote"), tr!("git.refs.add_remote")))
			},
			Self::Tags => Some((Icon::Plus, tr!("git.refs.new_tag"), tr!("git.refs.new_tag_at_head"))),
			Self::Stashes => {
				Some((Icon::Plus, tr!("git.refs.stash_changes"), tr!("git.refs.stash_changes")))
			},
			Self::Worktrees | Self::Submodules => None,
		}
	}

	fn group(self) -> NavGroup {
		let group = NavGroup::default().key(self.key()).label(&self.label());
		match self.action() {
			Some((icon, label, title)) => group.action((icon, &label, &title)),
			None => group,
		}
	}
}

/// Repository and user choices in the Refs tab.
#[derive(Default)]
pub struct Refs {
	/// The repository the tab last showed.
	pub(in crate::view::git) root: Option<Place>,
	/// Collapsed folder keys (`b:feature`, `b:feature/ui`) and remotes
	/// (`r:origin`).
	closed: Keys,
	/// The filter text.
	query: String,
	/// Sections folded while filtering (reset with the filter).
	shut: HashSet<Kind>,
	/// Pages past the first each list shows, by list key (`b:` branches,
	/// `r:<remote>` a remote's branches, `t:` tags).
	more: HashMap<String, usize>,
}

/// One section's content and header count.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Section {
	/// Header count (hits while filtering).
	count:   usize,
	/// What it lists.
	content: Content,
}

/// What a section lists.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Content {
	/// Rows (branches, worktrees, submodules).
	Rows(Vec<Row>),
	/// Remotes, each with its branches.
	Remotes(Vec<Remote>),
	/// A chip cloud (tags, stashes).
	Chips(Vec<Chip>),
}

impl Content {
	/// Nothing to list.
	const fn is_empty(&self) -> bool {
		match self {
			Self::Rows(v) => v.is_empty(),
			Self::Remotes(v) => v.is_empty(),
			Self::Chips(v) => v.is_empty(),
		}
	}
}

/// One row.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Row {
	/// What it is.
	item:  Item,
	/// Dim leading part of the label (a remote branch's folders).
	dim:   String,
	/// Label text.
	label: String,
	/// Nesting depth.
	depth: u8,
	/// Trailing meta.
	meta:  Meta,
	/// Checked out.
	cur:   bool,
}

/// A remote and its branches.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Remote {
	/// Its name.
	name:   String,
	/// Its branches (hits while filtering).
	count:  usize,
	/// Its sub-list is closed.
	closed: bool,
	/// Its branch rows (none when closed).
	rows:   Vec<Row>,
}

/// One chip.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Chip {
	/// What it is.
	item:   Item,
	/// Label text.
	label:  String,
	/// Tooltip.
	title:  String,
	/// The newest tag.
	latest: bool,
}

/// What a row or chip stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Item {
	/// A collapsible folder or remote (`key` in [`Refs::closed`]).
	Folder {
		/// Collapse key.
		key:    String,
		/// Collapsed.
		closed: bool,
	},
	/// A local branch.
	Branch {
		/// Full name.
		name:   String,
		/// Tip.
		target: Oid,
	},
	/// A remote-tracking branch.
	Remote {
		/// Remote name.
		remote: String,
		/// Name on the remote.
		name:   String,
		/// Tip.
		target: Oid,
	},
	/// A tag.
	Tag {
		/// Name.
		name:   String,
		/// Commit.
		target: Oid,
	},
	/// A stash entry.
	Stash {
		/// `stash@{index}`.
		index:  usize,
		/// Its commit.
		target: Oid,
	},
	/// A linked worktree or an ovnfs checkout.
	Worktree {
		/// Its root.
		path: PathBuf,
		/// Which of the two.
		kind: WorktreeKind,
	},
	/// A submodule.
	Submodule {
		/// Its path.
		path: String,
	},
	/// The `+N more` row (chip) ending list `key` ([`Refs::more`]).
	More {
		/// The list's key.
		key: String,
	},
}

impl Item {
	/// A branch keeps its row when its tip moves. A stash follows its
	/// commit, not the stack position that changes after a pop.
	fn identity(&self) -> (std::mem::Discriminant<Self>, OsString) {
		let path = match self {
			Self::Folder { key, .. } => key.into(),
			Self::Branch { name, .. } | Self::Tag { name, .. } | Self::Remote { name, .. } => {
				name.into()
			},
			Self::Stash { target, .. } => target.into(),
			Self::Worktree { path, .. } => path.as_os_str().to_owned(),
			Self::Submodule { path } | Self::More { key: path } => path.into(),
		};
		(std::mem::discriminant(self), path)
	}
}

/// A row's trailing meta.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Meta {
	/// Nothing.
	None,
	/// Plain text.
	Text(String),
	/// Ahead / behind counts.
	AheadBehind(u32, u32),
	/// Upstream gone.
	Gone,
}

/// Foot state and which kinds have anything.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Chrome {
	/// Commits loaded (and whether more exist).
	commits: (usize, bool),
	/// The branch footer.
	card:    Option<Card>,
	/// The in-progress operation: kind and conflicts.
	op:      Option<(OperationKind, Vec<String>)>,
	/// Kinds with something to list (remotes: any remote).
	present: [bool; 6],
}

/// The branch footer.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Card {
	/// Head label.
	head:     String,
	/// Detached.
	detached: bool,
	/// Upstream name.
	upstream: Option<String>,
	/// Ahead / behind.
	ab:       (u32, u32),
	/// Operations in flight.
	running:  Vec<String>,
	/// Unix seconds of the last fetch.
	fetched:  Option<i64>,
	/// Still loading.
	loading:  bool,
}

#[derive(Clone)]
enum RefItemAction {
	Filter(String),
	Click(Item),
	DblClick(Item),
	Context(Item, f32, f32),
	Nav(Kind, NavGroupAction),
	Finish(Op),
}

fn handle_action(app: &mut Tern, act: &RefItemAction) -> bool {
	match act {
		RefItemAction::Filter(query) => set_query(app, query),
		RefItemAction::Click(item) => {
			if refdrag::swallow_click(app) {
				return true;
			}
			click(app, item);
		},
		RefItemAction::DblClick(item) => double(app, item),
		RefItemAction::Context(item, x, y) => context(app, item, *x, *y),
		RefItemAction::Nav(kind, nav_act) => match *nav_act {
			NavGroupAction::Action => self::act(app, *kind),
			NavGroupAction::Toggle(folded) => fold(app, *kind, folded),
		},
		RefItemAction::Finish(op) => finish(app, op.clone()),
	}
	true
}

/// The keyboard shortcut can focus the field outside a render pass.
struct FilterFocus(NodeId);

/// Mounts the digest into the Files pane's Refs tab body (the pane calls
/// this once it mounted its tab bodies).
pub fn mount(app: &mut Tern) {
	let host = crate::view::files::tab_body(app, FilesTab::Refs);
	if !app.ui.contains(host) {
		return;
	}
	digest(app, host);
}

/// Projects the controls from the current repository and query. Only this
/// pass uses the section and status slots; the field owns keyboard routing.
fn digest(app: &mut Tern, host: NodeId) -> (NodeId, NodeId) {
	let repo = app.git.refs.root.is_some();
	let query = &app.git.refs.query;
	let mut input = NodeId::default();
	let mut list = NodeId::default();
	let mut foot = NodeId::default();
	let body = ui!(retain &mut app.ui, host =>
		<div class="ks">
			<label class="nv-filter" class:has={!query.is_empty()} class:gone={!repo}>
				<i:funnel/>
				<input ref={&mut input} placeholder={tr!("git.refs.filter_refs")}
					aria-label={tr!("git.refs.filter_refs")} autocomplete="off" spellcheck="false"
					on:input={|doc: &mut Document, ev: &mut stencil_ui::Event| {
						let query = doc.input_value(ev.target).to_owned();
						doc.emit(ev.current, RefItemAction::Filter(query));
					}}/>
				<button class="x" aria-label={tr!("git.refs.clear_filter")}
					title={tr!("git.refs.clear_filter_esc")}
					on:click={move |doc: &mut Document, ev: &mut stencil_ui::Event| {
						ev.prevent();
						doc.focus(input);
						crate::view::defer(doc, clear_filter);
					}}><i:x/></button>
			</label>
			<nav ref={&mut list} class="ks-list" aria-label={tr!("git.refs.refs")}>
				for kind in Kind::ALL, key = kind.key() {
					<NavGroup props={kind.group()} memo={kind}
						on:action={move |doc, node, action: &NavGroupAction| {
							doc.emit(node, RefItemAction::Nav(kind, *action));
							true
						}}/>
				}
			</nav>
			<div ref={&mut foot} class="ks-foot"/>
		</div>
	);
	if app.ui.state::<FilterFocus>(host).is_some() {
		return (list, foot);
	}
	app.ui.set_state(host, FilterFocus(input));
	if !query.is_empty() {
		app.ui.set_input_value(input, query);
	}
	app.ui
		.attach_component_sheets(body, "tn-git-refs", &[super::GRAPH, super::REFS]);
	for index in 0..Kind::ALL.len() {
		let root = app.ui.children(list)[index];
		app.ui
			.attach_component_sheets(root, "navgroup", &[super::GRAPH, super::REFS]);
	}
	app.ui.on_action::<RefItemAction>(body, |doc, act| {
		let act = act.clone();
		crate::view::defer(doc, move |app| {
			handle_action(app, &act);
		});
		true
	});
	wire_filter(app, input, list);
	wire_keys(app, list, input);
	(list, foot)
}

fn input(app: &Tern) -> Option<NodeId> {
	let host = crate::view::files::tab_body(app, FilesTab::Refs);
	app.ui.state::<FilterFocus>(host).map(|target| target.0)
}

/// The repository the tab acts on.
fn origin(app: &Tern) -> Option<Origin> {
	app.git.refs.root.clone().map(Origin::repo)
}

/// Esc clears, then leaves the filter. Down moves into the list.
fn wire_filter(app: &mut Tern, input: NodeId, list: NodeId) {
	app.ui
		.on(input, EventKind::KeyDown, move |doc, ev| match ev.key {
			Some(Key::Escape) => {
				ev.prevent();
				ev.stop();
				crate::view::defer(doc, move |app| {
					if app.git.refs.query.is_empty() {
						// Out of the filter: to the list's row, else the focused
						// pane.
						let stop = focusables_in(&app.ui, list).into_iter().find(|&n| {
							app.ui
								.attr(n, "tabindex")
								.and_then(|v| v.text().map(|t| t == "0"))
								== Some(true)
						});
						match stop {
							Some(row) => focus(app, row),
							None => crate::view::stage::focus_grid(app),
						}
					} else {
						clear_filter(app);
					}
				});
			},
			Some(Key::Down) => {
				ev.prevent();
				ev.stop();
				let first = focusables_in(doc, list).first().copied();
				if let Some(first) = first {
					doc.focus(first);
					doc.scroll_into_view(first, ScrollBlock::Nearest);
				}
			},
			_ => {},
		});
}

/// Navigate the list's rows, chips and section titles. Up from the first
/// returns to the filter; the list is one Tab stop ([`rove`]).
fn wire_keys(app: &mut Tern, list: NodeId, input: NodeId) {
	app.ui.set_state(list, TreeNav::default());
	app.ui.set_state(list, Selection::<NodeId>::new());
	app.ui.on(list, EventKind::FocusIn, move |doc, ev| {
		rove(doc, list, Some(ev.target));
	});
	app.ui.on(list, EventKind::KeyDown, move |doc, ev| {
		let Some(key) = ev.key else {
			return;
		};
		if ev.mods.primary || ev.mods.secondary || ev.mods.alt {
			return;
		}
		// Leave activation to the buttons and existing Git shortcuts to
		// the window. Other printable keys can drive type-ahead.
		if matches!(
			key,
			Key::Enter
				| Key::Char(
					'/' | 'j' | 'k' | 'w' | 'c' | 'r' | 'b' | 'v' | 'z' | 'e' | 's' | 'u' | 'x'
				)
		) {
			return;
		}
		let all = focusables_in(doc, list);
		let at = all.iter().position(|&n| n == ev.target);
		if matches!(key, Key::Up) && at == Some(0) {
			doc.focus(input);
			ev.prevent();
			ev.stop();
			return;
		}
		let labels: Vec<String> = all
			.iter()
			.map(|&node| {
				let label = doc
					.children(node)
					.iter()
					.copied()
					.find(|&child| doc.has_class(child, "lbl"))
					.unwrap_or(node);
				doc.text_content(label)
			})
			.collect();
		let rows: Vec<_> = all
			.iter()
			.enumerate()
			.map(|(i, &node)| {
				let depth = doc
					.attr(node, "data-ref-depth")
					.and_then(|v| v.text()?.parse::<usize>().ok())
					.unwrap_or(0);
				let expanded = doc
					.attr(node, "aria-expanded")
					.and_then(|v| v.text().map(|t| t == "true"));
				TreeNavRow {
					depth,
					has_children: expanded.is_some() && doc.has_class(node, "folder"),
					open: expanded == Some(true),
					label: &labels[i],
				}
			})
			.collect();
		let scroller = doc.closest(ev.target, ".ks-sub").unwrap_or(list);
		let driver = TreeDriver {
			root: list,
			scroller,
			stride: doc.zoom_of(list).window(24.0),
			nodes: TreeNodes::Roving(&all),
			keys: &all,
			rows: &rows,
			mode: TreeSelectMode::Cursor,
		};
		let page = driver.page(doc);
		let Some(nav) = doc.state_mut::<TreeNav>(list) else {
			return;
		};
		let action = nav.key(key, &rows, at, page, ev.time);
		let Some(mut selection) = doc.take_state::<Selection<NodeId>>(list) else {
			return;
		};
		selection.retain(|key| all.contains(key));
		if let Some(index) = at {
			selection.set_cursor(all[index]);
		}
		let action = driver.apply(doc, &mut selection, action);
		doc.set_state(list, selection);
		match action {
			TreeNavAction::Move(_) => {},
			TreeNavAction::Fold(_) => {
				if let Some(node) = at.map(|i| all[i])
					&& let Some(key) = doc
						.attr(node, "data-ref-fold")
						.and_then(|v| v.text().map(|t| t.into_owned()))
				{
					crate::view::defer(doc, move |app| {
						app.git.refs.closed.toggle(&key);
						sync(app);
					});
				}
			},
			TreeNavAction::Handled => {},
			TreeNavAction::Activate | TreeNavAction::Ignored => return,
		}
		ev.prevent();
		ev.stop();
	});
}

/// The list's buttons in document order, skipping hidden sections and the
/// insides of folded ones.
fn focusables_in(doc: &Document, list: NodeId) -> Vec<NodeId> {
	let mut out = Vec::new();
	let mut stack = vec![list];
	while let Some(node) = stack.pop() {
		let folded = doc.has_class(node, "nav-items") && doc.closest(node, ".collapsed").is_some();
		if folded || doc.has_class(node, "gone") {
			continue;
		}
		if doc.matches(node, "button") {
			out.push(node);
			continue;
		}
		stack.extend(doc.children(node).iter().rev().copied());
	}
	out
}

/// Makes one of the list's buttons its Tab stop (`tabindex="0"`, the
/// others `-1`): `stop`, else the one that was, else the first.
fn rove(doc: &mut Document, list: NodeId, stop: Option<NodeId>) {
	let all = focusables_in(doc, list);
	let stop = stop
		.filter(|s| all.contains(s))
		.or_else(|| {
			all.iter().copied().find(|&n| {
				doc.attr(n, "tabindex")
					.is_some_and(|v| v.text().is_some_and(|t| t == "0"))
			})
		})
		.or_else(|| all.first().copied());
	for n in all {
		let index = if Some(n) == stop { "0" } else { "-1" };
		if !doc
			.attr(n, "tabindex")
			.is_some_and(|v| v.text().is_some_and(|t| t == index))
		{
			doc.set_attr(n, "tabindex", index);
		}
	}
}

/// Focuses `node`, scrolling it into view.
fn focus(app: &mut Tern, node: NodeId) {
	app.ui.focus(node);
	app.ui.scroll_into_view(node, ScrollBlock::Nearest);
}

/// Sets the filter text (a new filter forgets folds made during the last).
fn set_query(app: &mut Tern, text: &str) {
	if text.trim().is_empty() || app.git.refs.query.trim().is_empty() {
		app.git.refs.shut.clear();
	}
	text.clone_into(&mut app.git.refs.query);
	sync(app);
}

/// Types `text` into the filter.
pub fn filter(app: &mut Tern, text: &str) {
	if let Some(input) = input(app) {
		app.ui.set_input_value(input, text);
	}
	set_query(app, text);
}

/// Empties the filter.
fn clear_filter(app: &mut Tern) {
	filter(app, "");
}

/// A click on section `kind`'s title folded (or unfolded) it: persisted,
/// or only for this filter while one is typed.
fn fold(app: &mut Tern, kind: Kind, folded: bool) {
	if app.git.refs.query.trim().is_empty() {
		set_folded(app, kind, folded);
	} else if folded {
		app.git.refs.shut.insert(kind);
	} else {
		app.git.refs.shut.remove(&kind);
	}
	sync(app);
}

/// Folds or unfolds section `kind` in this window.
pub fn set_folded(app: &mut Tern, kind: Kind, folded: bool) {
	app.change_chrome(|c| {
		c.refs_folded.retain(|k| k != kind.key());
		if folded {
			c.refs_folded.push(kind.key().to_owned());
		}
	});
}

/// Whether the tab (its filter or list) has keyboard focus.
pub fn has_focus(app: &Tern) -> bool {
	let host = crate::view::files::tab_body(app, FilesTab::Refs);
	app.ui
		.focused()
		.is_some_and(|f| app.ui.ancestors(f).any(|a| a == host))
}

/// `/` while the tab has focus: focuses the filter.
pub fn focus_filter(app: &mut Tern) {
	if let Some(input) = input(app) {
		app.ui.focus(input);
	}
}

/// The tab's shape for `state`: the filter, folded kinds and each section
/// (count, on screen, folded).
pub fn state(app: &Tern) -> serde_json::Value {
	let sections: Vec<serde_json::Value> = Kind::ALL
		.into_iter()
		.map(|kind| {
			let shown = section(app, kind);
			serde_json::json!({
				"kind": kind.key(),
				"count": shown.count,
				"shown": !shown.content.is_empty(),
				"folded": folded(app, kind),
			})
		})
		.collect();
	serde_json::json!({
		"filter": app.git.refs.query,
		"folded": app.session.window_chrome().refs_folded,
		"sections": sections,
	})
}

/// Whether section `kind` shows folded: persisted, or while filtering only
/// when folded during this filter.
fn folded(app: &Tern, kind: Kind) -> bool {
	if app.git.refs.query.trim().is_empty() {
		app.session
			.window_chrome()
			.refs_folded
			.iter()
			.any(|k| k == kind.key())
	} else {
		app.git.refs.shut.contains(&kind)
	}
}

/// Section `kind`'s header action.
fn act(app: &mut Tern, kind: Kind) {
	let Some(origin) = origin(app) else {
		return;
	};
	match kind {
		Kind::Branches => super::toolbar::new_branch(app, &origin),
		Kind::Remotes => super::dialog::open(app, &origin, Form::AddRemote),
		Kind::Tags => {
			let at = app.session.repos.get(&origin.root).and_then(|r| {
				r.sel
					.commit()
					.map(str::to_owned)
					.or_else(|| r.snap.head.oid().map(str::to_owned))
			});
			if let Some(at) = at {
				super::dialog::open(app, &origin, Form::CreateTag { at });
			}
		},
		Kind::Stashes => super::dialog::open(app, &origin, Form::Stash),
		Kind::Worktrees | Kind::Submodules => {},
	}
}

// ------------------------------------------------------------------ models

/// Section `kind` for the followed repository and filter (empty content:
/// the section hides).
fn section(app: &Tern, kind: Kind) -> Section {
	let Some(repo) = app
		.git
		.refs
		.root
		.as_ref()
		.and_then(|root| app.session.repos.get(root))
	else {
		let content = match kind {
			Kind::Remotes => Content::Remotes(Vec::new()),
			Kind::Tags => Content::Chips(Vec::new()),
			_ => Content::Rows(Vec::new()),
		};
		return Section { count: 0, content };
	};
	let snap = &repo.snap;
	let q = app.git.refs.query.trim().to_lowercase();
	let keep = |name: &str| q.is_empty() || name.to_lowercase().contains(&q);
	let mut closed = app.git.refs.closed.probe();
	match kind {
		Kind::Branches => {
			let current = snap.head.branch();
			let locals: Vec<&Branch> = snap
				.branches
				.iter()
				.filter(|b| b.remote.is_none() && keep(&b.name))
				.collect();
			let mut rows = Vec::new();
			let hidden = tree(
				&locals,
				|b| b.name.as_str(),
				"b:",
				0,
				&mut closed,
				!q.is_empty(),
				limit(app, "b:"),
				&mut rows,
				&|b, label, depth| Row {
					item: Item::Branch { name: b.name.clone(), target: b.target.clone() },
					dim: String::new(),
					label,
					depth,
					meta: if b.gone {
						Meta::Gone
					} else if b.ahead > 0 || b.behind > 0 {
						Meta::AheadBehind(b.ahead, b.behind)
					} else {
						Meta::None
					},
					cur: current == Some(b.name.as_str()),
				},
			);
			if hidden > 0 {
				rows.push(more_row(String::from("b:"), hidden, 0));
			}
			Section { count: locals.len(), content: Content::Rows(rows) }
		},
		Kind::Remotes => {
			let mut remotes = Vec::new();
			let mut count = 0;
			for remote in &snap.remotes {
				let mut list: Vec<&Branch> = snap
					.branches
					.iter()
					.filter(|b| {
						b.remote.as_deref() == Some(&remote.name)
							&& !b.name.ends_with("/HEAD")
							&& keep(&b.name)
					})
					.collect();
				if list.is_empty() && !q.is_empty() {
					continue;
				}
				let total = list.len();
				count += total;
				let is_closed = q.is_empty() && closed.is_closed(&["r:", &remote.name]);
				let rows = if is_closed {
					Vec::new()
				} else {
					let key = format!("r:{}", remote.name);
					least(&mut list, limit(app, &key), |a, b| a.short().cmp(b.short()));
					let mut rows: Vec<Row> = list
						.iter()
						.map(|b| {
							let name = b.short();
							let (dim, leaf) = name.rsplit_once('/').map_or(("", name), |(d, l)| (d, l));
							Row {
								item:  Item::Remote {
									remote: remote.name.clone(),
									name:   name.to_owned(),
									target: b.target.clone(),
								},
								dim:   if dim.is_empty() {
									String::new()
								} else {
									format!("{dim}/")
								},
								label: leaf.to_owned(),
								depth: 1,
								meta:  Meta::None,
								cur:   false,
							}
						})
						.collect();
					if total > list.len() {
						rows.push(more_row(key, total - list.len(), 1));
					}
					rows
				};
				remotes.push(Remote {
					name: remote.name.clone(),
					count: total,
					closed: is_closed,
					rows,
				});
			}
			Section { count, content: Content::Remotes(remotes) }
		},
		Kind::Tags => {
			let newest = snap
				.tags
				.iter()
				.min_by(|a, b| version_cmp(&b.name, &a.name))
				.map(|t| t.name.as_str());
			let mut tags: Vec<_> = snap.tags.iter().filter(|t| keep(&t.name)).collect();
			let total = tags.len();
			least(&mut tags, limit(app, "t:"), |a, b| version_cmp(&b.name, &a.name));
			let mut chips: Vec<Chip> = tags
				.into_iter()
				.map(|t| Chip {
					item:   Item::Tag { name: t.name.clone(), target: t.target.clone() },
					label:  t.name.clone(),
					title:  format!("{} · {}", t.name, short(&t.target)),
					latest: newest == Some(t.name.as_str()),
				})
				.collect();
			if total > chips.len() {
				let label = more_label(total - chips.len());
				chips.push(Chip {
					item: Item::More { key: String::from("t:") },
					title: label.clone(),
					label,
					latest: false,
				});
			}
			Section { count: total, content: Content::Chips(chips) }
		},
		Kind::Stashes => {
			let now = fmt::now();
			let rows: Vec<Row> = snap
				.stashes
				.iter()
				.map(|s| (s, stash_label(&s.message)))
				.filter(|(_, l)| keep(l))
				.map(|(s, label)| Row {
					item: Item::Stash { index: s.index, target: s.target.clone() },
					dim: String::new(),
					label,
					depth: 0,
					meta: Meta::Text(stencil_time::ago(now, s.time, stencil_time::Format::COMPACT)),
					cur: false,
				})
				.collect();
			Section { count: rows.len(), content: Content::Rows(rows) }
		},
		Kind::Worktrees => {
			let rows: Vec<Row> = snap
				.worktrees
				.iter()
				.filter(|w| keep(&w.name))
				.map(|w| Row {
					item:  Item::Worktree { path: w.path.clone(), kind: w.kind },
					dim:   String::new(),
					label: w.name.clone(),
					depth: 0,
					meta:  Meta::Text(match (&w.branch, w.changes) {
						(Some(b), 0) => b.clone(),
						(Some(b), n) => format!("{b} · {n}"),
						(None, 0) => tr!("git.refs.detached").into_owned(),
						(None, n) => tr!("git.refs.detached_n", n = n),
					}),
					cur:   false,
				})
				.collect();
			Section { count: rows.len(), content: Content::Rows(rows) }
		},
		Kind::Submodules => {
			let rows: Vec<Row> = snap
				.submodules
				.iter()
				.filter(|s| keep(&s.path))
				.map(|s| Row {
					item:  Item::Submodule { path: s.path.clone() },
					dim:   String::new(),
					label: s.path.clone(),
					depth: 0,
					meta:  Meta::Text(
						match s.state {
							SubmoduleState::Current => std::borrow::Cow::Borrowed(short(&s.oid)),
							SubmoduleState::Uninitialized => tr!("git.refs.not_initialized"),
							SubmoduleState::Modified => tr!("git.refs.modified"),
							SubmoduleState::Conflicted => tr!("git.refs.conflicted"),
						}
						.into_owned(),
					),
					cur:   false,
				})
				.collect();
			Section { count: rows.len(), content: Content::Rows(rows) }
		},
	}
}

/// A stash message without git's `On <branch>: ` prefix, or `WIP on
/// <branch>: <sha> ` for a stash without a message.
fn stash_label(message: &str) -> String {
	let Some((head, rest)) = message
		.split_once(": ")
		.filter(|(_, rest)| !rest.is_empty())
	else {
		return message.to_owned();
	};
	if head.starts_with("On ") {
		return rest.to_owned();
	}
	if !head.starts_with("WIP on ") {
		return message.to_owned();
	}
	rest
		.split_once(' ')
		.filter(|(sha, subject)| {
			sha.len() >= 7 && sha.bytes().all(|b| b.is_ascii_hexdigit()) && !subject.is_empty()
		})
		.map_or(rest, |(_, subject)| subject)
		.to_owned()
}

/// Version-aware name order: digit runs compare as numbers, and a
/// pre-release (`v1.0.0-rc1`) sorts before its release (`v1.0.0`).
fn version_cmp(a: &str, b: &str) -> Ordering {
	let (mut x, mut y) = (a, b);
	loop {
		match (x.is_empty(), y.is_empty()) {
			(true, true) => return Ordering::Equal,
			(true, false) => {
				return if y.starts_with('-') {
					Ordering::Greater
				} else {
					Ordering::Less
				};
			},
			(false, true) => {
				return if x.starts_with('-') {
					Ordering::Less
				} else {
					Ordering::Greater
				};
			},
			(false, false) => {},
		}
		let run = |s: &str| {
			let digit = s.starts_with(|c: char| c.is_ascii_digit());
			let end = s
				.find(|c: char| c.is_ascii_digit() != digit)
				.unwrap_or(s.len());
			(digit, end)
		};
		let ((dx, ex), (dy, ey)) = (run(x), run(y));
		let (rx, ry) = (&x[..ex], &y[..ey]);
		let ord = if dx && dy {
			let (tx, ty) = (rx.trim_start_matches('0'), ry.trim_start_matches('0'));
			tx.len().cmp(&ty.len()).then_with(|| tx.cmp(ty))
		} else {
			rx.cmp(ry)
		};
		if ord != Ordering::Equal {
			return ord;
		}
		x = &x[ex..];
		y = &y[ey..];
	}
}

/// Rows list `key` shows: [`PAGE`] for its first page and each one its
/// `+N more` row opened.
fn limit(app: &Tern, key: &str) -> usize {
	PAGE * (1 + app.git.refs.more.get(key).copied().unwrap_or(0))
}

/// The `+N more` row ending list `key`, `hidden` refs past it.
fn more_row(key: String, hidden: usize, depth: u8) -> Row {
	Row {
		item: Item::More { key },
		dim: String::new(),
		label: more_label(hidden),
		depth,
		meta: Meta::None,
		cur: false,
	}
}

/// The `+N more` label of an entry showing `hidden` refs past a page.
pub(super) fn more_label(hidden: usize) -> String {
	tr!("git.refs.count_more", count = hidden)
}

/// Keeps the first `n` of `items` in `cmp` order, sorted, without sorting
/// the rest.
pub(super) fn least<T>(items: &mut Vec<T>, n: usize, mut cmp: impl FnMut(&T, &T) -> Ordering) {
	if items.len() > n {
		items.select_nth_unstable_by(n, &mut cmp);
		items.truncate(n);
	}
	items.sort_by(cmp);
}

/// Appends `items` as a folder tree on `/` (flat when `flat`) until `out`
/// holds `limit` rows: folders keyed `prefix + path`, leaves built by
/// `leaf(item, label, depth)`. Returns how many items the limit left out.
#[allow(clippy::too_many_arguments, reason = "a private recursive builder")]
fn tree<T>(
	items: &[&T],
	name: fn(&T) -> &str,
	prefix: &str,
	depth: u8,
	closed: &mut Probe<'_>,
	flat: bool,
	limit: usize,
	out: &mut Vec<Row>,
	leaf: &dyn Fn(&T, String, u8) -> Row,
) -> usize {
	if flat {
		let shown = items.len().min(limit.saturating_sub(out.len()));
		out.extend(
			items[..shown]
				.iter()
				.map(|item| leaf(item, name(item).to_owned(), depth)),
		);
		return items.len() - shown;
	}
	let mut sorted: Vec<&T> = items.to_vec();
	sorted.sort_by(|a, b| name(a).cmp(name(b)));
	nest(&sorted, name, prefix, "", depth, closed, limit, out, leaf)
}

/// One level of [`tree`]: names under `path` (a folder path ending in `/`
/// or empty) until `out` holds `limit` rows. Returns how many items the
/// limit left out.
#[allow(clippy::too_many_arguments, reason = "a private recursive builder")]
fn nest<T>(
	items: &[&T],
	name: fn(&T) -> &str,
	prefix: &str,
	path: &str,
	depth: u8,
	closed: &mut Probe<'_>,
	limit: usize,
	out: &mut Vec<Row>,
	leaf: &dyn Fn(&T, String, u8) -> Row,
) -> usize {
	let mut hidden = 0;
	let mut i = 0;
	while i < items.len() {
		if out.len() >= limit {
			return hidden + items.len() - i;
		}
		let rest = &name(items[i])[path.len()..];
		match rest.split_once('/') {
			None => {
				out.push(leaf(items[i], rest.to_owned(), depth));
				i += 1;
			},
			Some((folder, _)) => {
				let sub = format!("{path}{folder}/");
				let end = items[i..]
					.iter()
					.position(|t| !name(t).starts_with(&sub))
					.map_or(items.len(), |n| i + n);
				let is_closed = closed.is_closed(&[prefix, path, folder]);
				out.push(Row {
					item: Item::Folder { key: closed.key().to_owned(), closed: is_closed },
					dim: String::new(),
					label: folder.to_owned(),
					depth,
					meta: Meta::Text((end - i).to_string()),
					cur: false,
				});
				if !is_closed {
					hidden +=
						nest(&items[i..end], name, prefix, &sub, depth + 1, closed, limit, out, leaf);
				}
				i = end;
			},
		}
	}
	hidden
}

/// Foot state and which kinds have anything.
fn chrome(app: &Tern) -> Chrome {
	let Some(repo) = app
		.git
		.refs
		.root
		.as_ref()
		.and_then(|root| app.session.repos.get(root))
	else {
		return Chrome { commits: (0, false), card: None, op: None, present: [false; 6] };
	};
	let snap = &repo.snap;
	let current = snap.branches.iter().find(|b| b.current);
	let (head, detached) = match &snap.head {
		Head::Branch { name, .. } => (name.clone(), false),
		Head::Detached { oid } => (short(oid).to_owned(), true),
	};
	let present = [
		snap.branches.iter().any(|b| b.remote.is_none()),
		!snap.remotes.is_empty(),
		!snap.tags.is_empty(),
		!snap.stashes.is_empty(),
		!snap.worktrees.is_empty(),
		!snap.submodules.is_empty(),
	];
	Chrome {
		commits: (snap.commits.len(), snap.has_more),
		card: Some(Card {
			head,
			detached,
			upstream: current.and_then(|b| b.upstream.clone()),
			ab: current.map_or_default(|b| (b.ahead, b.behind)),
			running: repo.running.iter().map(|p| p.label.clone()).collect(),
			fetched: repo.last_fetch,
			loading: !repo.ready,
		}),
		op: snap
			.operation
			.as_ref()
			.map(|o| (o.kind, o.conflicts.clone())),
		present,
	}
}

/// `No stashes, worktrees or submodules` for the kinds without `present`.
fn fold_line(present: [bool; 6]) -> String {
	let empty: Vec<String> = Kind::ALL
		.iter()
		.zip(present)
		.filter(|&(_, p)| !p)
		.map(|(k, _)| k.label().to_lowercase())
		.collect();
	match empty.as_slice() {
		[] => String::new(),
		[one] => tr!("git.refs.no_one", one = one),
		[init @ .., last] => tr!("git.refs.no_value_or_last", value = init.join(", "), last = last),
	}
}

// -------------------------------------------------------------------- sync

/// While the tab shows, follows the focused repository (opening it once)
/// and brings the tab to it: sections and foot, each only when it changed.
///
/// Hidden, it follows nothing, so moving focus between checkouts opens no
/// repository for it.
pub fn sync(app: &mut Tern) {
	let _span = tracing::trace_span!("git_refs_sync").entered();
	let host = crate::view::files::tab_body(app, FilesTab::Refs);
	if !app.ui.contains(host) {
		return;
	}
	if !crate::view::files::is_open(app) || crate::view::files::tab(app) != FilesTab::Refs {
		app.git.refs.root = None;
		return;
	}
	// Empty while the repository is found, and after a failed open (the
	// Files pane hides the tab outside a checkout).
	app.git.refs.root = super::focused_root(app).and_then(|dir| app.session.repos.open(&dir).root());
	let repo = app.git.refs.root.is_some();
	let chrome = chrome(app);
	let filtering = !app.git.refs.query.trim().is_empty();
	let mut hits = 0;
	let (list, foot) = digest(app, host);
	let kept = super::keep(&mut app.ui, list);
	for (index, kind) in Kind::ALL.into_iter().enumerate() {
		let next = section(app, kind);
		hits += next.count;
		let root = app.ui.children(list)[index];
		let group = *app
			.ui
			.component_state::<NavGroup>(root)
			.expect("mounted ref section");
		mount_section(app, group, next);
		let fold = folded(app, kind);
		group.set_collapsed(&mut app.ui, fold);
	}
	let line = if repo && !filtering {
		fold_line(chrome.present)
	} else {
		String::new()
	};
	let miss = repo && filtering && hits == 0;
	let query = &app.git.refs.query;
	ui!(retain &mut app.ui, list =>
		<div style="display:contents">
			<div class="nav-fold" class:gone={line.is_empty()}><span class="lbl">{line}</span></div>
			<div class="nv-empty" class:gone={!miss}>
				if miss { {tr!("git.refs.no_refs_match_value", value = query.trim())} }
			</div>
		</div>
	);
	super::refocus(&mut app.ui, list, kept);
	rove(&mut app.ui, list, None);
	sync_chrome(&mut app.ui, foot, chrome);
}

/// Replaces a section's content and count (hidden when empty).
fn mount_section(app: &mut Tern, group: NavGroupHandle, section: Section) {
	let origin = origin(app);
	let section = Rc::new(section);
	// The repo is part of the input: even identical branch names may
	// have to arm a drag from a different checkout.
	app.ui
		.memo::<Section, _>(group.root, (origin.clone(), Rc::clone(&section)), |doc, root| {
			doc.toggle_class(root, "gone", section.content.is_empty());
			group.set_count(doc, section.count);
			match &section.content {
				Content::Rows(rows) => patch_rows(doc, group.items, origin.as_ref(), rows),
				Content::Remotes(remotes) => patch_remotes(doc, group.items, origin.as_ref(), remotes),
				Content::Chips(chips) => patch_chips(doc, group.items, origin.as_ref(), chips),
			}
		});
}

fn ref_target_of(item: &Item) -> Option<RefTarget> {
	match item {
		Item::Branch { name, .. } => Some(RefTarget { name: name.clone(), tag: false }),
		Item::Remote { remote, name, .. } => {
			Some(RefTarget { name: format!("{remote}/{name}"), tag: false })
		},
		Item::Tag { name, .. } => Some(RefTarget { name: name.clone(), tag: true }),
		_ => None,
	}
}

fn row_icon(row: &Row) -> Icon {
	match &row.item {
		Item::Folder { .. } => Icon::Folder,
		Item::Branch { .. } => super::ref_label::icon(super::ref_label::Identity {
			kind:     stencil_git::model::RefKind::Branch,
			local:    true,
			head:     row.cur,
			checkout: false,
		}),
		Item::Remote { .. } => super::ref_label::icon(super::ref_label::Identity {
			kind:     stencil_git::model::RefKind::Branch,
			local:    true,
			head:     false,
			checkout: false,
		}),
		Item::Tag { .. } => super::ref_label::icon(super::ref_label::Identity {
			kind:     stencil_git::model::RefKind::Tag,
			local:    false,
			head:     false,
			checkout: false,
		}),
		Item::Stash { .. } => Icon::Stash,
		Item::Worktree { kind, .. } => super::ref_label::icon(super::ref_label::Identity {
			kind:     stencil_git::model::RefKind::Worktree,
			local:    false,
			head:     false,
			checkout: *kind == WorktreeKind::Checkout,
		}),
		Item::Submodule { .. } => Icon::Box,
		Item::More { .. } => Icon::More,
	}
}

fn row_title(row: &Row) -> String {
	match &row.item {
		Item::Worktree { path, kind: WorktreeKind::Checkout } => tr!(
			"git.refs.ovnfs_checkout_value_value2",
			value = &row.label,
			value2 = stencil_i18n::Arg::display(&path.display())
		),
		_ => format!("{}{}", row.dim, row.label),
	}
}

/// A row or chip keeps one current command target. A ref that moves
/// during a refresh dispatches its new tip without replacing the button.
fn bind_item(doc: &mut Document, node: NodeId, origin: Option<&Origin>, item: &Item) {
	if doc.state::<Item>(node).is_none() {
		doc.on(node, EventKind::Click, |doc, ev| {
			if let Some(item) = doc.state::<Item>(ev.current).cloned() {
				doc.emit(ev.current, RefItemAction::Click(item));
			}
		});
		doc.on(node, EventKind::DblClick, |doc, ev| {
			if let Some(item) = doc.state::<Item>(ev.current).cloned() {
				doc.emit(ev.current, RefItemAction::DblClick(item));
			}
		});
		doc.on(node, EventKind::PointerDown, |doc, ev| {
			if (ev.button == PointerButton::Secondary
				|| (ev.button == PointerButton::Primary && ev.mods.secondary))
				&& let Some(item) = doc.state::<Item>(ev.current).cloned()
			{
				doc.emit(ev.current, RefItemAction::Context(item, ev.x, ev.y));
				ev.prevent();
				ev.stop();
			}
		});
	}
	doc.set_state(node, item.clone());
	if let Some(origin) = origin
		&& let Some(target) = ref_target_of(item)
	{
		refdrag::attach_doc(doc, origin, node, &target);
	}
}

fn buttons<T>(
	doc: &mut Document,
	parent: NodeId,
	origin: Option<&Origin>,
	rows: &[T],
	item: fn(&T) -> &Item,
	patch: impl Fn(&mut Document, NodeId, &T),
) {
	let render = |doc: &mut Document, node, row: &T| {
		bind_item(doc, node, origin, item(row));
		patch(doc, node, row);
	};
	doc.reconcile_children(
		parent,
		rows.iter().map(|row| (parent, item(row).identity(), row)),
		|doc, _, _, row| {
			let node = doc.create(Tag::Button);
			render(doc, node, row);
			node
		},
		|doc, node, _, row| render(doc, node, row),
	);
}

fn patch_rows(doc: &mut Document, container: NodeId, origin: Option<&Origin>, rows: &[Row]) {
	buttons(
		doc,
		container,
		origin,
		rows,
		|row| &row.item,
		|doc, node, row| {
			let fold_key = match &row.item {
				Item::Folder { key, .. } => Some(key.as_str()),
				_ => None,
			};
			let folder = fold_key.is_some();
			let closed = matches!(row.item, Item::Folder { closed: true, .. });
			let more = matches!(row.item, Item::More { .. });
			let class = if row.depth > 0 {
				format!("nav-row depth-{}", row.depth.min(4))
			} else {
				String::from("nav-row")
			};
			ui!(patch doc, node =>
				<button class={class} class:cur={row.cur} class:folder={folder}
					class:closed={closed} class:more={more} title={row_title(row)}
					data-ref-depth={row.depth.to_string()}
					aria-expanded={folder.then_some(if closed { "false" } else { "true" })}
					data-ref-fold={fold_key}>
					if folder { <i:chev class="fchev"/> }
					<i:{row_icon(row)}/>
					<span class="lbl">
						if row.dim.is_empty() {
							{&row.label}
						} else {
							<span class="dim">{&row.dim}</span><span>{&row.label}</span>
						}
					</span>
					<span class="meta">
						match &row.meta {
							Meta::None => {},
							Meta::Text(t) => { {t} },
							Meta::Gone => { <span class="gone">{tr!("git.refs.gone")}</span> },
							Meta::AheadBehind(a, b) => {
								<span class="ab">
									if *a > 0 { <span class="up">{format!("↑{a}")}</span> }
									if *b > 0 { <span class="dn">{format!("↓{b}")}</span> }
								</span>
							},
						}
					</span>
				</button>
			);
		},
	);
}

fn patch_remotes(doc: &mut Document, items: NodeId, origin: Option<&Origin>, remotes: &[Remote]) {
	// The button and its independently scrolling subgroup are siblings.
	let entries = remotes.iter().flat_map(|remote| {
		[false, true]
			.into_iter()
			.take(if remote.rows.is_empty() { 1 } else { 2 })
			.map(move |sub| (items, (remote.name.clone(), sub), remote))
	});
	let render = |doc: &mut Document, node: NodeId, sub: bool, remote: &Remote| {
		if sub {
			let ovf = remote.rows.len() > SUB_ROWS;
			ui!(patch doc, node =>
				<div class="ks-sub" class:ovf={ovf}
					on:scroll={move |doc, ev| {
						if ovf {
							let s = ev.current;
							let end = doc.node(s).scroll[1] >= doc.max_scroll(s)[1] - 1.0;
							doc.toggle_class(s, "end", end);
						}
					}}/>
			);
			patch_rows(doc, node, origin, &remote.rows);
		} else {
			let key = format!("r:{}", remote.name);
			let item = Item::Folder { key: key.clone(), closed: remote.closed };
			bind_item(doc, node, origin, &item);
			let title = format!(
				"{} · {}",
				remote.name,
				tr!("git.refs.count_plural_one_branch_other_branches", count = remote.count)
			);
			ui!(patch doc, node =>
				<button class="nav-row folder ks-remote" class:closed={remote.closed}
					aria-expanded={if remote.closed { "false" } else { "true" }}
					title={title} data-ref-depth="0" data-ref-fold={key}>
					<i:chev class="fchev"/>
					<i:globe/>
					<span class="lbl">{&remote.name}</span>
					<span class="meta">{remote.count}</span>
				</button>
			);
		}
	};
	doc.reconcile_children(
		items,
		entries,
		|doc, _, (_, sub), remote| {
			let node = doc.create(if *sub { Tag::Div } else { Tag::Button });
			render(doc, node, *sub, remote);
			node
		},
		|doc, node, (_, sub), remote| render(doc, node, *sub, remote),
	);
}

fn patch_chips(doc: &mut Document, items: NodeId, origin: Option<&Origin>, chips: &[Chip]) {
	let cloud = ui!(retain doc, items => <div class="ks-cloud"/>);
	buttons(
		doc,
		cloud,
		origin,
		chips,
		|chip| &chip.item,
		|doc, node, chip| {
			ui!(patch doc, node =>
				<button class="ks-chip" class:latest={chip.latest}
					class:more={matches!(chip.item, Item::More { .. })} title={&chip.title}>
					<span>{&chip.label}</span>
				</button>
			);
		},
	);
}

/// A plain click: folders and remotes toggle, refs jump to their commit in
/// a git block, stashes open in its inspector, worktrees and submodules
/// open in git blocks of their own.
fn click(app: &mut Tern, item: &Item) {
	match item {
		Item::Folder { key, .. } => {
			app.git.refs.closed.toggle(key);
			sync(app);
			return;
		},
		Item::More { key } => {
			*app.git.refs.more.entry(key.clone()).or_default() += 1;
			sync(app);
			return;
		},
		_ => {},
	}
	let Some(root) = app.git.refs.root.clone() else {
		return;
	};
	match item {
		Item::Folder { .. } | Item::More { .. } => {},
		Item::Branch { target, .. } | Item::Remote { target, .. } | Item::Tag { target, .. } => {
			if super::reveal(app, &root).is_none() {
				return;
			}
			app.session.repos.with(&root, |repo, _| {
				repo.close_file();
				repo.jump(target);
			});
			app.render();
		},
		Item::Stash { target, .. } => {
			if super::reveal(app, &root).is_none() {
				return;
			}
			app.session
				.repos
				.with(&root, |repo, _| repo.inspect(target));
			app.render();
		},
		Item::Worktree { path, .. } => go(app, &root, root.at(path.clone())),
		Item::Submodule { path } => {
			let to = stencil_files::proto::join(&root.root, path.as_bytes());
			go(app, &root, root.at(to));
		},
	}
}

/// Shows the repository at `to` (a worktree or submodule of `from`'s, on
/// its host): the tab's git block on `from` goes there in place (its Back
/// returns), else a block on it opens.
fn go(app: &mut Tern, from: &Place, to: Place) {
	if let Some(id) = super::block_for(app, from) {
		super::navigate(app, id, &to);
	} else {
		super::reveal(app, &to);
		app.render();
	}
}

/// A double click checks the ref out (applies a stash).
fn double(app: &mut Tern, item: &Item) {
	let Some(origin) = origin(app) else {
		return;
	};
	let op = match item {
		Item::Branch { name, .. } => Op::Checkout(name.clone()),
		Item::Remote { remote, name, .. } => Op::Checkout(format!("{remote}/{name}")),
		Item::Tag { name, .. } => Op::CheckoutDetached(name.clone()),
		Item::Stash { index, .. } => Op::StashApply(*index),
		_ => return,
	};
	super::run(app, &origin, op);
	app.render();
}

/// Right-click: the ref's menu.
fn context(app: &mut Tern, item: &Item, x: f32, y: f32) {
	let Some(origin) = origin(app) else {
		return;
	};
	match item {
		Item::Branch { name, .. } => menus::branch(app, &origin, name, None, x, y),
		Item::Remote { remote, name, .. } => menus::branch(app, &origin, name, Some(remote), x, y),
		Item::Tag { name, .. } => menus::tag(app, &origin, name, x, y),
		Item::Stash { index, .. } => menus::stash(app, &origin, *index, x, y),
		Item::Folder { key, .. } if key.starts_with("b:") => {
			menus::branch_folder(app, &origin, &key[2..], x, y);
		},
		Item::Folder { key, .. } if key.starts_with("r:") => {
			let remote = key[2..].to_owned();
			// Open on the web only for a remote with a web page.
			let web = app.session.repos.get(&origin.root).is_some_and(|r| {
				r.snap
					.remotes
					.iter()
					.any(|x| x.name == remote && menus::remote_page(&x.url).is_some())
			});
			let mut items = vec![
				stencil_kit::MenuItem::new(tr!("git.refs.fetch"))
					.lead(Icon::Fetch)
					.on_click({
						let origin = origin.clone();
						move |doc| {
							let origin = origin.clone();
							crate::view::defer(doc, move |app| {
								app.session.repos.fetch(&origin.root);
								app.render();
							});
						}
					}),
			];
			if web {
				items.push(
					stencil_kit::MenuItem::new(tr!("git.refs.open_on_the_web"))
						.lead(Icon::Globe)
						.on_click({
							let (origin, remote) = (origin.clone(), remote.clone());
							move |doc| {
								let (origin, remote) = (origin.clone(), remote.clone());
								crate::view::defer(doc, move |app| {
									menus::open_remote(app, &origin, &remote);
								});
							}
						}),
				);
			}
			items.extend([
				stencil_kit::MenuItem::new(tr!("git.refs.copy_url"))
					.lead(Icon::Copy)
					.on_click({
						let (root, remote) = (origin.root.clone(), remote.clone());
						move |doc| {
							let (root, remote) = (root.clone(), remote.clone());
							crate::view::defer(doc, move |app| {
								let url = app.session.repos.get(&root).and_then(|r| {
									r.snap
										.remotes
										.iter()
										.find(|x| x.name == remote)
										.map(|x| x.url.clone())
								});
								if let Some(url) = url {
									menus::copy(app, &url);
								}
							});
						}
					}),
				stencil_kit::MenuItem::separator(),
				stencil_kit::MenuItem::new(tr!("git.refs.remove_ellipsis"))
					.lead(Icon::Trash)
					.danger()
					.on_click(move |doc| {
						let origin = origin.clone();
						let remote = remote.clone();
						crate::view::defer(doc, move |app| {
							super::dialog::open(app, &origin, Form::Confirm {
								title:  tr!(
									"git.refs.remove_remote_remote",
									remote = stencil_i18n::Arg::display(&remote)
								),
								body:   tr!("git.refs.its_remote_tracking_branches_are_deleted")
									.into_owned(),
								action: tr!("git.refs.remove").into_owned(),
								danger: true,
								op:     Op::RemoveRemote(remote),
							});
						});
					}),
			]);
			menus::open_at(app, x, y, items);
		},
		_ => {},
	}
}

/// Syncs the operation card and the branch footer.
fn sync_chrome(doc: &mut Document, foot: NodeId, c: Chrome) {
	let op_card = c.op.map(|(kind, mut conflicts)| {
		let more = conflicts.len().saturating_sub(6);
		conflicts.truncate(6);
		(kind.label(), conflicts, more)
	});
	let branch_card = c.card.map(|k| {
		let (n, more) = c.commits;
		let commits = if more {
			tr!("git.refs.n_commits", n = n)
		} else {
			tr!("git.refs.count_plural_one_commit_other_commits", count = n)
		};
		let base = match &k.upstream {
			_ if k.detached => tr!("git.refs.detached_head"),
			Some(upstream) => std::borrow::Cow::Borrowed(upstream.as_str()),
			None => tr!("git.refs.no_upstream"),
		};
		let detail = format!("{base} · {commits}");
		let fetched = k.fetched.map_or_default(|t| {
			tr!(
				"git.refs.fetched_value",
				value = stencil_time::ago(fmt::now(), t, stencil_time::Format::COMPACT)
			)
		});
		let ab_title = tr!(
			"git.refs.value_ahead_value2_behind_fetched",
			value = k.ab.0,
			value2 = k.ab.1,
			fetched = &fetched
		);
		let running = k
			.running
			.into_iter()
			.next()
			.or_else(|| k.loading.then(|| tr!("git.refs.loading").into_owned()));
		(k.detached, k.head, k.ab, ab_title, detail, running)
	});
	ui!(patch doc, foot =>
		<div class="ks-foot">
		if let Some((kind_lbl, conflicts, more)) = op_card {
			<div class="op-card">
				<div class="sc-title"><i:warn/>{tr!("git.refs.value_in_progress", value = super::fmt::capitalize(&kind_lbl))}</div>
				<ul style:display={conflicts.is_empty().then_some(Keyword::None)}>
					for path in conflicts, key = path.clone() {
						<li>{path}</li>
					}
					if more > 0 {
						<li>{more_label(more)}</li>
					}
				</ul>
				<div class="row">
					<button class="btn sm" on:click={RefItemAction::Finish(Op::Abort)}>{tr!("git.refs.abort")}</button>
					<button class="btn sm on" on:click={RefItemAction::Finish(Op::Continue)}>{tr!("git.refs.continue")}</button>
				</div>
			</div>
		}
		if let Some((detached, head, ab, ab_title, detail, running)) = branch_card {
			<div class="gb-branch">
				<div class="r1" class:detached={detached} title={head.clone()}>
					if detached { <i:commit/> } else { <i:branch/> }
					<span class="nm">{head}</span>
					if !detached {
						<span class="ab" title={ab_title}>
							<span>{format!("↑{}", ab.0)}</span>
							<span>{format!("↓{}", ab.1)}</span>
						</span>
					}
				</div>
				<div class="r2" title={detail.clone()}>{detail}</div>
				if let Some(label) = running {
					<div class="run">
						<StatusDot props={StatusDot::new(DotState::Live)}/>
						<span class="lbl">{label}</span>
					</div>
				}
			</div>
		}
		</div>
	);
}

/// The operation card's Abort / Continue.
fn finish(app: &mut Tern, op: Op) {
	if let Some(origin) = origin(app) {
		super::run(app, &origin, op);
		app.render();
	}
}

#[cfg(test)]
mod tests {
	use std::cmp::Ordering;

	use super::{Item, Keys, Meta, Row, fold_line, least, nest, stash_label, version_cmp};

	#[cfg(native)]
	#[test]
	fn folding_refs_does_not_change_another_open_window() {
		use super::{Kind, Tern, folded, set_folded};
		use crate::{session::Session, settings};

		let window = |settings| Tern::new(Session::new(settings, std::env::temp_dir(), true));
		let mut a = window(settings::Settings::default());
		let mut b = window(settings::Settings::default());
		set_folded(&mut a, Kind::Branches, true);
		settings::publish(&a.session.settings);
		assert!(b.session.follow_saved().is_some());

		assert!(folded(&a, Kind::Branches));
		assert!(!folded(&b, Kind::Branches));
		assert!(folded(&window(a.session.settings.clone()), Kind::Branches));
	}

	fn leaf(name: &&str, label: String, depth: u8) -> Row {
		Row {
			item: Item::Tag { name: (*name).to_owned(), target: String::new() },
			dim: String::new(),
			label,
			depth,
			meta: Meta::None,
			cur: false,
		}
	}

	fn labels(rows: &[Row]) -> Vec<(String, u8)> {
		rows.iter().map(|r| (r.label.clone(), r.depth)).collect()
	}

	#[test]
	fn names_nest_into_folders_and_closed_folders_hide_children() {
		let names = ["a", "feat/x", "feat/y/z", "main"];
		let items: Vec<&&str> = names.iter().collect();
		let mut out = Vec::new();
		let keys = Keys::default();
		let hidden =
			nest(&items, |n: &&str| *n, "b:", "", 0, &mut keys.probe(), usize::MAX, &mut out, &leaf);
		assert_eq!(hidden, 0);
		assert_eq!(labels(&out), [
			("a".into(), 0),
			("feat".into(), 0),
			("x".into(), 1),
			("y".into(), 1),
			("z".into(), 2),
			("main".into(), 0)
		]);
		let closed = Keys::from_iter([String::from("b:feat")]);
		let mut out = Vec::new();
		nest(&items, |n: &&str| *n, "b:", "", 0, &mut closed.probe(), usize::MAX, &mut out, &leaf);
		assert_eq!(labels(&out), [("a".into(), 0), ("feat".into(), 0), ("main".into(), 0)]);
		assert!(matches!(&out[1].item, Item::Folder { closed: true, .. }));
		assert_eq!(out[1].meta, Meta::Text(String::from("2")), "the folder counts its branches");
	}

	#[test]
	fn a_full_tree_counts_the_branches_it_left_out_inside_and_after_a_folder() {
		let names = ["a", "feat/x", "feat/y/z", "main"];
		let items: Vec<&&str> = names.iter().collect();
		let keys = Keys::default();
		let mut out = Vec::new();
		let hidden = nest(&items, |n: &&str| *n, "b:", "", 0, &mut keys.probe(), 3, &mut out, &leaf);
		assert_eq!(labels(&out), [("a".into(), 0), ("feat".into(), 0), ("x".into(), 1)]);
		assert_eq!(hidden, 2, "feat/y/z and main are left out");
		assert_eq!(out[1].meta, Meta::Text(String::from("2")), "the folder still counts all of its");
	}

	#[test]
	fn least_keeps_the_first_n_in_order() {
		let mut v = vec![5, 3, 9, 1, 7, 2];
		least(&mut v, 3, Ord::cmp);
		assert_eq!(v, [1, 2, 3]);
		let mut short = vec![2, 1];
		least(&mut short, 3, Ord::cmp);
		assert_eq!(short, [1, 2]);
	}

	#[test]
	fn stash_labels_drop_the_branch_prefix() {
		assert_eq!(stash_label("On main: fix later"), "fix later");
		assert_eq!(stash_label("WIP on feature/x: 1a2b3c4 subject"), "subject");
		assert_eq!(stash_label("custom: kept"), "custom: kept");
	}

	#[test]
	fn tags_order_by_version_with_prereleases_before_releases() {
		let mut tags = vec!["v0.9.0", "v1.0.0", "v0.10.0", "v1.0.0-rc1", "v1.1.0", "v1.0.0-rc2"];
		tags.sort_by(|a, b| version_cmp(b, a));
		assert_eq!(tags, ["v1.1.0", "v1.0.0", "v1.0.0-rc2", "v1.0.0-rc1", "v0.10.0", "v0.9.0"]);
		assert_eq!(version_cmp("v01", "v1"), Ordering::Equal);
	}

	#[test]
	fn empty_kinds_fold_into_one_line() {
		let (t, f) = (true, false);
		assert_eq!(fold_line([t, t, t, f, f, f]), "No stashes, worktrees or submodules");
		assert_eq!(fold_line([t, f, t, t, t, t]), "No remotes");
		assert_eq!(fold_line([t; 6]), "");
	}
}

//! Files: the file tree pane beside the stage, in every layout, at its left
//! or its right ([`FilesSide`]; `styles/files.css`; the state is
//! [`crate::filetree`]).
//!
//! The pane hangs just outside the stage (`right:100%`, the settings
//! sheet's mirror; on the right `left:100%`, beyond the Agent Inspector's
//! column) and the stage gives up its width (an inline margin on the stage,
//! [`super::stage::make_room`]), so it keeps the stage's top and bottom
//! under every layout's bars and joins the active tab the way the
//! terminals do. Nothing mounts, no thread starts and no file is read
//! until it first shows.
//!
//! Tabs: **Files** (the tree), **Changes** (the working tree's staging
//! lists and commit composer, [`crate::view::git::changes`]) and **Refs**
//! (the ref digest, [`crate::view::git::refs`]). They show only while the
//! pane follows a git checkout ([`crate::view::git::focused_root`]): as
//! one-click tabs in the title bar over the pane or in its header where
//! they have room ([`band`]), else dropping down from the title ([`switch`]);
//! the chosen tab is kept ([`filetree::FilesTab`]). A git tab's body lies
//! over the tree, which stays laid out (hidden, not removed), so coming
//! back finds its rows and scroll as they were; the tree's keys apply on
//! the Files tab only.
//!
//! DOM:
//!
//! ```text
//! nav.ft[aria-label=Files]   (.t-changes / .t-refs: that tab shows; .tabs: the segmented switcher
//!                            shows the views, [`band`])
//!   header.ft-head
//!     button.ft-title  glyph · root name · host chip · chevron (the views' door, [`switch`])
//!     div.ft-tools     pin · plugins · more (new file, collapse all, …) · div.ft-fv (the views as
//!                      segments, with Side tabs or on the right, [`band::Segments`]) · hide
//!     div.ft-views[role=tablist]  Files · Changes · Branches & tags, dropped from the title
//!   div.ft-filter   funnel · input · count (shown on ⌘F or /)
//!   div.ft-main                 a retained fragment ([`sync_retention`])
//!     div.ft-body[role=tree]   the scroller: div.rows virtual container (rows.rs)
//!     div.ft-path              the folders the scrolled rows sit in, over the top (rows.rs)
//!     div.ft-ta                the type-ahead chip
//!     div.ft-state             loading, empty, nothing-to-follow and no-match cards
//!     div.ft-tab.changes       the Changes tab's body (view/git/changes)
//!     div.ft-tab.refs          the Refs tab's body (view/git/refs.rs)
//!   footer.ft-foot  the selection's count or "Not live" (shown when either applies)
//!   div.ft-grip               the resize edge
//! ```
//!
//! Keys, pointer and type-ahead live in [`input`], the rows in [`rows`],
//! the context menus in [`menu`], file operations and the inline
//! rename field in [`ops`], drag and drop in [`drag`], the file rows'
//! hover card in [`flyout`].
//!
//! A folder the tree can't show (deleted, no permission) shows no error:
//! the pane slides away while the Files tab follows it and slides back once
//! it follows one it can ([`shows`]).
//!
//! On the phone the pane never shows: Files is a page over the focused
//! pane, one folder at a time ([`phone`]).

pub mod band;
pub mod drag;
pub mod flyout;
pub mod input;
pub mod menu;
pub mod ops;
pub mod order;
pub mod phone;
pub mod rows;
mod switch;

use std::path::{Path, PathBuf};

use stencil_files::{
	model::{Load, NodeIx},
	proto::{Prio, rel_of},
};
use stencil_kit::{
	Kbd, ToastLevel, TypeAhead,
	motion::{flip_spring, presented},
	rows as vrows,
};
use stencil_ui::{
	Document, NodeId, PointerButton, RetainedComponent, ScrollBlock, Sheet, Tag, TimerId,
	anim::{AnimId, Fill},
	css::{Length, Property as P},
	gfx::Rect,
	sheet, ui,
};
use tern_icons::Icon;

use super::{
	Tern, file,
	reactive::{self, Change, Phase, Reaction},
	services::Capability,
	zoom,
};
use crate::{
	filetree::{self, Effect, FilesTab, RootKey},
	session::{file::FileRef, hosts},
	settings::{DEFAULT_TREE_WIDTH, FilesSide, MAX_TREE_WIDTH, MIN_TREE_WIDTH},
};

pub(in crate::view) const FILES: Sheet = sheet!("../../../styles/files.css", effects);
const LAYOUT: Sheet = sheet!("../../../styles/files-layout.css");

/// The stage owns delivery while switching between desktop and phone.
/// Folder I/O still starts only on first show.
pub(in crate::view) fn install(app: &mut Tern) {
	let owner = app.stage.root();
	stencil_kit::add_sheets(&mut app.ui, &[LAYOUT]);
	let bar = super::tabbar::bar(app);
	app.ui.attach_component_sheets(bar, "tn-tabbar", &[FILES]);
	reactive::install::<FilesPane>(&mut app.ui, owner, ());
	app.subscribe(owner, &[Capability::FileTree], poll);
	drag::install(app);
}

impl Reaction for FilesPane {
	type Props = ();

	const PHASE: Phase = Phase::Details;

	fn react(app: &mut Tern, _: NodeId, _: &(), _: Change) {
		sync(app);
	}
}

/// Below this stage width (px) the pane overlays the stage instead of
/// pushing it.
const NARROW: f32 = 480.0;
/// How long the pane's slide takes (ms): the stage's panes give way or grow
/// back over it too.
const SLIDE_MS: f64 = 280.0;
/// How long the pane's parts take to arrive one after another as it slides
/// in (ms; files.css `.enter`).
const ENTER_MS: f64 = 320.0;

/// Where the pane stands beside the stage ([`sync_width`]).
#[derive(Clone, Copy, PartialEq, Eq)]
struct Place {
	/// The stage's margin it stands in (px): 0 while hidden or overlaid.
	room: u16,
	/// It floats over a narrow stage.
	over: bool,
	/// The side of the stage it is on.
	side: FilesSide,
}

/// The pane riding the stage's edge in or out ([`sync_width`]).
struct Slide {
	/// Its travel (`None`: it showed where it lands).
	anim: Option<AnimId>,
	/// The timer that ends it.
	end:  TimerId,
	/// It is sliding out.
	out:  bool,
}

/// The current folder and selection shown by [`FilesPane`].
#[derive(Clone, Debug, Default, PartialEq)]
struct HeadProps {
	/// A root is open.
	has_root:    bool,
	/// Root name (or resolving folder name when pending).
	name:        String,
	/// Resolving a root directory.
	pending:     bool,
	/// Remote host's name.
	host:        String,
	/// Pinned.
	pinned:      bool,
	/// Selected count (> 1: the foot counts it).
	selected:    usize,
	/// Live.
	live:        bool,
	/// The host is reconnecting.
	offline:     bool,
	/// The block doesn't report its directory.
	unreported:  bool,
	/// Plugin header buttons.
	plugins:     Vec<crate::plugins::PaneButton>,
	/// Active tab.
	tab:         FilesTab,
	/// Whether the pane follows a git checkout.
	in_repo:     bool,
	/// The header offers the segments ([`band::in_header`]).
	header_tabs: bool,
	/// One-click tabs replace the title's dropdown ([`band::holds`]).
	view_tabs:   bool,
}

/// The state card shown over the body.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum CardProps {
	#[default]
	None,
	Loading,
	Empty,
	Nothing,
	NoMatch(String),
}

/// Retained props for [`FilesPane`].
#[derive(Clone, PartialEq)]
struct PaneProps {
	head:         HeadProps,
	filter_on:    bool,
	filter_count: String,
	filter_clear: bool,
	ta_text:      String,
	ta_miss:      bool,
	renaming:     bool,
	card:         CardProps,
}

/// Actions emitted from [`FilesPane`] and its timers/observers to [`Tern`].
#[derive(Clone)]
pub(super) enum TreeAction {
	SwitchToggle,
	ChooseTab(FilesTab),
	TogglePin,
	MoreMenu(NodeId),
	ToggleOpen,
	Plugin { plugin: String, id: String },
	NewFile,
	OpenFolder,
	GripDown { current: NodeId, x: f32 },
	GripMove(f32),
	GripUp,
	ResetWidth,
	FlushStore,
	SlideEnd,
	SyncCard,
	RevealDone { row: usize, focus: bool },
	Prefetch(NodeIx),
	EndTypeAhead(f64),
	Spring(NodeIx),
}

/// The desktop Files pane's retained component.
struct FilesPane;

impl RetainedComponent for FilesPane {
	type Action = std::convert::Infallible;
	type Props<'a> = PaneProps;
	type State = ();

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("tn-files", &FILES));

	fn mount(doc: &mut Document, parent: NodeId, props: PaneProps) -> (NodeId, ()) {
		let root = doc.create(Tag::Nav);
		doc.append(parent, root);
		Self::patch(doc, root, &mut (), props);
		(root, ())
	}

	fn patch(doc: &mut Document, root: NodeId, (): &mut (), props: PaneProps) {
		let head = &props.head;
		let tail = head.has_root.then(|| name_tail(&head.name)).flatten();
		let display_name = if head.has_root || head.pending {
			head.name.clone()
		} else {
			stencil_i18n::tr!("files_carly.files_mod.no_folder").into_owned()
		};
		let pin_title = if head.pinned {
			"Follow the focused block"
		} else if head.unreported {
			"Pin this folder · this block doesn't report its directory"
		} else {
			"Pin this folder"
		};
		let body_aria = if head.has_root {
			stencil_i18n::tr!("files_carly.files_mod.files_name", name = head.name.as_str())
		} else {
			stencil_i18n::tr!("files_carly.files_mod.files").into_owned()
		};
		let meta_text = if !head.has_root {
			String::new()
		} else if head.selected > 1 {
			stencil_i18n::tr!(
				"files_carly.files_mod.count_selected",
				count = stencil_i18n::Arg::display(&head.selected)
			)
		} else if !head.live {
			stencil_i18n::tr!("files_carly.files_mod.not_live").into_owned()
		} else {
			String::new()
		};
		let retention = if props.renaming {
			stencil_ui::Retention::NONE
		} else {
			stencil_ui::Retention::FRAGMENT
		};
		let mut input = NodeId::default();
		ui!(patch doc, root =>
			<nav class="ft"
				class:offline={head.offline}
				class:tabs={head.view_tabs}
				class:t-changes={head.tab == FilesTab::Changes}
				class:t-refs={head.tab == FilesTab::Refs}
				aria-label={stencil_i18n::tr!("files_carly.files_mod.files")}>
				<header class="ft-head" class:pinned={head.pinned}
					class:segmented={head.header_tabs && head.view_tabs}
					style:--ft-pb={head.plugins.len()}>
					<button class="ft-title" type="button" disabled={(!head.in_repo).then_some(true)}
						title={head.has_root.then_some(head.name.as_str())}
						on:click={TreeAction::SwitchToggle}>
						<span class="ft-gl" aria-hidden="true"><i:folder/></span>
						<span class="ft-name" class:mid={tail.is_some()} class:none={!head.has_root && !head.pending}>
							if let Some(at) = tail {
								<span class="h">{&head.name[..at]}</span>
								<span class="t">{&head.name[at..]}</span>
							} else {
								{display_name.as_str()}
							}
						</span>
						<span class="ft-host" class:on={!head.host.is_empty()} class:off={head.offline}
							title={(!head.host.is_empty()).then_some(head.host.as_str())}>
							{head.host.as_str()}
						</span>
						<span class="ft-tc" aria-hidden="true"><i:chev/></span>
					</button>
					<div class="ft-tools">
						<button class="icon-btn ft-hb ft-rv ft-opt" class:on={head.pinned}
							aria-pressed={if head.pinned { "true" } else { "false" }}
							title={pin_title}
							aria-label={stencil_i18n::tr!("files_carly.files_mod.pin_folder")}
							on:click={TreeAction::TogglePin}><i:pin/></button>
						<span class="ft-plugins" class:on={!head.plugins.is_empty()}>
							for b in &head.plugins, key = (b.plugin.clone(), b.id.clone()) {
								<button class="icon-btn ft-hb ft-rv ft-plugin"
									data-plugin={b.plugin.as_str()}
									data-id={b.id.as_str()}
									title={b.title.as_str()}
									aria-label={b.title.as_str()}
									on:click={TreeAction::Plugin { plugin: b.plugin.clone(), id: b.id.clone() }}>
									<Icon props={tern_surface::icons::named(&b.icon).unwrap_or(Icon::Puzzle)}/>
								</button>
							}
						</span>
						<button class="icon-btn ft-hb ft-rv"
							title={stencil_i18n::tr!("files_carly.files_mod.more")}
							aria-label={stencil_i18n::tr!("files_carly.files_mod.more")}
							on:click={|doc, ev| { doc.emit(ev.current, TreeAction::MoreMenu(ev.current)); }}>
							<i:more/>
						</button>
						if head.header_tabs {
							<band::Segments props={(band::Placement::Header, head.view_tabs.then_some(head.tab))}/>
						}
						<button class="icon-btn ft-hb ft-hide"
							title={toggle_title(true)}
							aria-label={stencil_i18n::tr!("files_carly.files_mod.hide_files")}
							on:click={TreeAction::ToggleOpen}><i:sidebar/></button>
					</div>
					<div class="ft-views" role="tablist"
						aria-label={stencil_i18n::tr!("files_carly.files_mod.files_pane")}>
						<button class="ft-view" class:on={head.tab == FilesTab::Files}
							role="tab" aria-selected={if head.tab == FilesTab::Files { "true" } else { "false" }}
							style="--i:0" on:click={TreeAction::ChooseTab(FilesTab::Files)}>
							<i:files/><span>{stencil_i18n::tr!("files_carly.files_mod.files")}</span>
						</button>
						<button class="ft-view" class:on={head.tab == FilesTab::Changes}
							role="tab" aria-selected={if head.tab == FilesTab::Changes { "true" } else { "false" }}
							style="--i:1" on:click={TreeAction::ChooseTab(FilesTab::Changes)}>
							<i:diff/><span>{stencil_i18n::tr!("files_carly.files_mod.changes")}</span>
						</button>
						<button class="ft-view" class:on={head.tab == FilesTab::Refs}
							role="tab" aria-selected={if head.tab == FilesTab::Refs { "true" } else { "false" }}
							style="--i:2" on:click={TreeAction::ChooseTab(FilesTab::Refs)}>
							<i:branch/><span>{stencil_i18n::tr!("files_carly.files_mod.branches_and_tags")}</span>
						</button>
					</div>
				</header>
				<div class="ft-filter" hidden={!props.filter_on}>
					<i:funnel/>
					<input ref={&mut input} type="text"
						placeholder={stencil_i18n::tr!("files_carly.files_mod.filter_files")}
						spellcheck="false"
						aria-label={stencil_i18n::tr!("files_carly.files_mod.filter_files")}/>
					<span class="ft-count">{props.filter_count.as_str()}</span>
				</div>
				<div class="ft-main" retain={retention}>
					<div class="ft-body" role="tree" tabindex="-1"
						aria-multiselectable="true" aria-label={body_aria}>
						<div class="rows" style="position:relative;flex:none;width:100%"/>
					</div>
					<div class="kit-bar-host"/>
					<div class="ft-path" aria-hidden="true"/>
					<div class="ft-ta" class:on={!props.ta_text.is_empty()} class:miss={props.ta_miss}
						aria-hidden="true">{props.ta_text.as_str()}</div>
					<div class="ft-state" class:on={!matches!(props.card, CardProps::None)}>
						match &props.card {
							CardProps::None => {},
							CardProps::Loading => {
								for (idx, w) in [46.0f32, 62.0, 38.0, 55.0, 70.0, 42.0].into_iter().enumerate(), key = idx {
									<div class="ft-skel" style:--w={Length::Percent(w)}>
										<span class="sk-ic"/><span class="sk-l"/>
									</div>
								}
							},
							CardProps::Empty => {
								<div class="ft-calm">
									<div class="ft-calm-t">{stencil_i18n::tr!("files_carly.files_mod.this_folder_is_empty")}</div>
									<button class="btn sm" on:click={TreeAction::NewFile}>
										<i:file-plus/>{stencil_i18n::tr!("files_carly.files_mod.new_file")}
									</button>
								</div>
							},
							CardProps::Nothing => {
								<div class="ft-calm">
									<div class="ft-calm-t">{stencil_i18n::tr!("files_carly.files_mod.no_folder")}</div>
									<button class="btn sm" on:click={TreeAction::OpenFolder}>
										<i:folder-go/>{stencil_i18n::tr!("files_carly.files_mod.open_folder")}
									</button>
								</div>
							},
							CardProps::NoMatch(q) => {
								<div class="ft-nomatch">
									<div class="ft-nomatch-t">{stencil_i18n::tr!("files_carly.files_mod.no_files_match")}<em>{q.as_str()}</em></div>
									<div class="ft-nomatch-h"><Kbd key="esc"/>{stencil_i18n::tr!("files_carly.files_mod.clears_the_filter")}</div>
								</div>
							},
						}
					</div>
					<div class="ft-tab changes" role="tabpanel"
						aria-label={stencil_i18n::tr!("files_carly.files_mod.changes")} tabindex="-1"/>
					<div class="ft-tab refs" role="tabpanel"
						aria-label={stencil_i18n::tr!("files_carly.files_mod.refs")} tabindex="-1"/>
				</div>
				<footer class="ft-foot" class:on={!meta_text.is_empty()}>
					<span class="ft-meta">{meta_text.as_str()}</span>
				</footer>
				<div class="ft-grip" role="separator" aria-orientation="vertical"
					aria-description={stencil_i18n::tr!("files_carly.files_mod.drag_to_resize_double_click_for_the_default_width")}
					on:pointerdown={|doc, ev| {
						if ev.button != PointerButton::Primary {
							return;
						}
						ev.stop();
						ev.prevent();
						doc.emit(ev.current, TreeAction::GripDown { current: ev.current, x: ev.x });
					}}
					on:pointermove={|doc, ev| {
						doc.emit(ev.current, TreeAction::GripMove(ev.x));
					}}
					on:pointerup={TreeAction::GripUp}
					on:dblclick={TreeAction::ResetWidth}/>
			</nav>
		);
		if props.filter_clear && !doc.input_value(input).is_empty() {
			doc.set_input_value(input, "");
		}
	}
}

/// State of the Files pane, shared with the phone presentation.
#[derive(Default)]
pub struct TreeView {
	/// The mounted pane. Its component owns its slots.
	pub root:     NodeId,
	/// The zoom the rows were last filled at (0 before the first fill).
	zoom:         f32,
	/// The body's scroll offset at the last fill, in the sheet's px: a new
	/// zoom keeps it (layouts at the new zoom may clamp the offset first).
	top:          f32,
	/// Rows' places among their siblings.
	sets:         rows::Sets,
	/// Document time (ms) the loading card went up; a skeleton that showed
	/// stays at least [`SKELETON_HOLD_MS`] ([`card_props`]).
	loading_at:   Option<f64>,
	/// Where it was last placed.
	place:        Option<Place>,
	/// Shown (the stage's margin changes at once: [`sync_width`]).
	open:         bool,
	/// The pane's views in the title bar over it.
	pub band:     band::Band,
	/// The slide in or out under way.
	slide:        Option<Slide>,
	/// The pane left with a tab sliding out on the carousel and is out of
	/// its room until the carousel settles ([`depart`], [`land`]).
	away:         bool,
	/// The drag of the pane's edge under way.
	grip:         Option<Grip>,
	/// Type-to-select.
	pub ta_buf:   TypeAhead,
	/// Whether the type-ahead buffer missed.
	ta_miss:      bool,
	/// The last root shown (for scroll save/restore).
	last_root:    Option<RootKey>,
	/// A pointer rests on a closed folder since (ms): prefetch after 250.
	pub hover:    Option<(NodeIx, f64)>,
	/// The row holding the hover tooltip (`title`), cleared when rows
	/// refill.
	pub titled:   Option<NodeId>,
	/// The filter field shows.
	filter_on:    bool,
	/// A key is being handled (`input::keydown`): the rows it folds show
	/// without moving ([`sync_rows`]).
	keyed:        bool,
	/// The active file auto-reveal last revealed.
	revealed:     Option<FileRef>,
	/// A compact row's earlier segment the row acts on (the row's last
	/// folder and the segment index), set by clicking it: it applies to that
	/// row wherever it moves, never to the row that comes to sit at its index.
	pub segment:  Option<(NodeIx, u16)>,
	/// The files generation last saved and when (ms).
	saved:        (u64, f64),
	/// The row settings and index option the rows were built for.
	view_key:     Option<(stencil_files::model::View, bool)>,
	/// UI thread CPU time (ms) the last filter answer took to apply: the
	/// results' model and the rows, with the style and layout their scroll
	/// forced (`state`).
	pub apply_ms: f64,
	/// Drag and drop state ([`drag`]).
	pub drag:     drag::DragState,
	/// Operation UI state: the rename field, a phantom new entry
	/// ([`ops`]).
	pub ops:      ops::OpsState,
	/// The hover card's timing ([`flyout`]).
	pub flyout:   flyout::Flyout,
	/// The phone's page ([`phone`]).
	pub phone:    phone::Page,
}

/// Walks only direct children along `path` (fixed slots of [`FilesPane`]),
/// never scanning the virtualized rows or git tab bodies.
fn part(doc: &Document, root: NodeId, path: &[&str]) -> Option<NodeId> {
	if !doc.contains(root) {
		return None;
	}
	path.iter().try_fold(root, |parent, class| {
		doc.children(parent)
			.iter()
			.copied()
			.find(|&n| doc.has_class(n, class))
	})
}

fn mounted(app: &Tern) -> bool {
	app.ui.component_state::<FilesPane>(app.tree.root).is_some()
}

pub(super) fn body(app: &Tern) -> NodeId {
	part(&app.ui, app.tree.root, &["ft-main", "ft-body"]).unwrap_or_default()
}

pub(super) fn input_node(app: &Tern) -> NodeId {
	part(&app.ui, app.tree.root, &["ft-filter"])
		.and_then(|filter| {
			app.ui
				.children(filter)
				.iter()
				.copied()
				.find(|&n| app.ui.node(n).tag() == Some(Tag::Input))
		})
		.unwrap_or_default()
}

pub(super) fn items(app: &Tern) -> Option<NodeId> {
	part(&app.ui, app.tree.root, &["ft-main", "ft-body", "rows"])
}

impl TreeView {
	/// The `div.ft-path` node inside the mounted pane.
	pub(super) fn path_node(&self, doc: &Document) -> NodeId {
		part(doc, self.root, &["ft-main", "ft-path"]).unwrap_or_default()
	}
}

/// The switcher's `(title, tabs, tab_buttons)` nodes for [`switch`].
pub(super) fn switch_nodes(app: &Tern) -> Option<(NodeId, NodeId, [NodeId; 3])> {
	let head = part(&app.ui, app.tree.root, &["ft-head"])?;
	let title = part(&app.ui, head, &["ft-title"])?;
	let tabs = part(&app.ui, head, &["ft-views"])?;
	let &[b0, b1, b2] = app.ui.children(tabs) else {
		return None;
	};
	Some((title, tabs, [b0, b1, b2]))
}

/// Whether the tree (or its filter) has keyboard focus.
pub fn has_focus(app: &Tern) -> bool {
	mounted(app)
		&& app
			.ui
			.focused()
			.is_some_and(|f| f == app.tree.root || app.ui.ancestors(f).any(|a| a == app.tree.root))
}

/// Whether the pane is on in this window (what the toggles show); it shows
/// unless [`unreadable`].
pub const fn is_open(app: &Tern) -> bool {
	app.session.window_chrome().files.open
}

/// Whether the Files tab follows a folder it can't show
/// ([`filetree::Root::failed`]): the pane stays out of the way meanwhile.
fn unreadable(app: &Tern) -> bool {
	app.session.files.root().is_some_and(filetree::Root::failed) && tab(app) == FilesTab::Files
}

/// Whether the pane shows: on, and not [`unreadable`].
pub fn shows(app: &Tern) -> bool {
	is_open(app) && !unreadable(app)
}

/// Whether the pane follows a git checkout (its Changes and Refs tabs
/// show).
pub fn in_repo(app: &Tern) -> bool {
	super::git::focused_root(app).is_some()
}

/// The tab the pane shows: the chosen one, the tree outside a git
/// checkout.
pub fn tab(app: &Tern) -> FilesTab {
	let chosen = app.session.files.tab;
	if chosen == FilesTab::Files || in_repo(app) {
		chosen
	} else {
		FilesTab::Files
	}
}

/// Where `tab`'s body mounts: the tree's scroller for Files, else the
/// tab's host over it (`NodeId::default()` until the pane mounts).
pub fn tab_body(app: &Tern, tab: FilesTab) -> NodeId {
	let class = match tab {
		FilesTab::Files => "ft-body",
		FilesTab::Changes => "changes",
		FilesTab::Refs => "refs",
	};
	part(&app.ui, app.tree.root, &["ft-main", class]).unwrap_or_default()
}

/// Schedules a debounced flush of the filetree store on `app.tree.root`.
fn schedule_flush(app: &mut Tern) {
	let root = app.tree.root;
	if root != NodeId::default() {
		app.ui.debounce(root, 2100.0, move |doc| {
			doc.emit(root, TreeAction::FlushStore);
		});
	}
}

/// Shows the pane on `tab`, keeping the choice.
pub fn show_tab(app: &mut Tern, tab: FilesTab) {
	set_open(app, true);
	if app.session.files.tab != tab {
		filetree::set_tab(&mut app.session, tab);
		if !app.session.files.headless {
			schedule_flush(app);
		}
	}
	app.render();
}

/// Brings the views' column and the bodies to the tab shown.
fn sync_tabs(app: &mut Tern) {
	let repo = in_repo(app);
	let menu = repo && !band::holds(app);
	let shown = (tab(app), repo, menu);
	let Some((_, tabs, _)) = switch_nodes(app) else {
		return;
	};
	let had_focus = has_focus(app);
	if !app.ui.memo::<FilesTab, _>(tabs, shown, |doc, tabs| {
		stencil_kit::focus::rove(doc, tabs);
	}) {
		return;
	}
	switch::offer(app, menu);
	// Focus stays in the pane, on the tab now shown (on the views while
	// their arrows move through them).
	let on_views = app.ui.focused().is_some_and(|f| {
		app.ui
			.ancestors(f)
			.any(|a| a == tabs || (!menu && app.ui.has_class(a, "ft-fv")))
	});
	if had_focus && !on_views {
		focus_tab(app);
	}
}

/// Gives the shown tab keyboard focus: the tree's rows, or a git tab's
/// body.
fn focus_tab(app: &mut Tern) {
	match tab(app) {
		FilesTab::Files => focus_rows(app),
		other => {
			let body = tab_body(app, other);
			app.ui.focus(body);
		},
	}
}

/// Dispatches [`TreeAction`]s emitted by [`FilesPane`] and its
/// timers/observers.
fn on_tree_action(app: &mut Tern, action: &TreeAction) -> bool {
	match action {
		TreeAction::SwitchToggle => switch::toggle(app),
		TreeAction::ChooseTab(tab) => switch::choose(app, *tab),
		TreeAction::TogglePin => toggle_pin(app),
		TreeAction::MoreMenu(node) => menu::more(app, *node),
		TreeAction::ToggleOpen => toggle(app),
		TreeAction::Plugin { plugin, id } => {
			let files = plugin_input(app);
			crate::plugins::files_button(app, plugin, id, &files);
		},
		TreeAction::NewFile => ops::new_entry(app, false, ops::Destination::Cursor),
		TreeAction::OpenFolder => open_folder(app),
		TreeAction::GripDown { current, x } => grip_down(app, *current, *x),
		TreeAction::GripMove(x) => grip_move(app, *x),
		TreeAction::GripUp => grip_up(app),
		TreeAction::ResetWidth => set_width(app, DEFAULT_TREE_WIDTH),
		TreeAction::FlushStore => app.session.files.store.flush_due(false),
		TreeAction::SlideEnd => end_slide(app),
		TreeAction::SyncCard => sync(app),
		TreeAction::RevealDone { row, focus } => reveal_done(app, *row, *focus),
		TreeAction::Prefetch(node) => prefetch(app, *node),
		TreeAction::EndTypeAhead(deadline) => {
			if app.tree.ta_buf.deadline() == Some(*deadline) {
				input::end_type_ahead(app);
			}
		},
		TreeAction::Spring(node) => drag::spring_open(app, *node),
	}
	true
}

/// Mounts the pane beside the stage (first show only).
fn mount(app: &mut Tern) {
	if let Some(tab) = app.session.window_chrome().files_tab {
		app.session.files.tab = tab;
	} else {
		filetree::restore_tab(&mut app.session);
	}
	let stage = app.stage.root();
	let stride = rows::stride(app);
	let props = pane_props(app, in_repo(app));
	let root = app.ui.mount_component::<FilesPane>(stage, props);
	app.tree.root = root;
	let tabs = part(&app.ui, root, &["ft-head", "ft-views"]).expect("mounted Files pane tabs");
	let items = items(app).expect("mounted Files pane items");
	let body = part(&app.ui, root, &["ft-main", "ft-body"]).expect("mounted Files pane body");
	// Beside the scroller, not in it: the body's edge fades would cut the bar.
	let bar_host =
		part(&app.ui, root, &["ft-main", "kit-bar-host"]).expect("mounted Files pane bar host");
	stencil_kit::Scrollbar::attach(&mut app.ui, bar_host, body).observe_content(&mut app.ui, items);
	app.ui
		.set_uniform_items(items, stencil_ui::ItemSelection::Widget, 0, stride);
	app.ui.on_item_demand(items, |doc, items| {
		if doc.items_pending(items) {
			// Binding the viewport patches its own DOM. A tree action would
			// present the whole window and bind the same rows a second time.
			crate::view::defer_tracked(doc, rows::demand);
		}
	});
	app.ui.on_action::<TreeAction>(root, |doc, action| {
		let action = action.clone();
		crate::view::defer(doc, move |app| {
			on_tree_action(app, &action);
		});
		true
	});
	stencil_kit::focus::roving(&mut app.ui, tabs, stencil_kit::focus::Axis::Column);
	switch::attach(app);
	input::attach(app);
	drag::attach(app);
	// The git tabs' bodies, filled at once (the git views synced before
	// the pane mounted in this render).
	super::git::changes::mount(app);
	super::git::refs::mount(app);
	super::git::changes::sync(app);
	super::git::refs::sync(app);
}

/// What the Files toggles do now: "Hide Files" while the pane shows.
pub fn toggle_label(open: bool) -> std::borrow::Cow<'static, str> {
	if open {
		stencil_i18n::tr!("files_carly.files_mod.hide_files")
	} else {
		stencil_i18n::tr!("files_carly.files_mod.show_files")
	}
}

/// A Files toggle's tooltip: its label and ⌃⌘E.
pub fn toggle_title(open: bool) -> String {
	format!("{}  {}", toggle_label(open), super::commands::Command::Files.shortcut())
}

/// The tab bar owns both Files toggles, including the vertical rail's.
fn sync_toggles(app: &mut Tern, open: bool) {
	let bar = super::tabbar::bar(app);
	if app
		.ui
		.memo::<FilesPane, _>(bar, (open, stencil_i18n::revision()), |doc, bar| {
			let title = toggle_title(open);
			for button in doc
				.query_all_in(bar, ".tn-files-t")
				.expect("Files toggle selector")
			{
				ui!(patch doc, button =>
					<button aria-pressed={if open { "true" } else { "false" }} title={title.as_str()}/>
				);
			}
		}) {
		app.bar.set_bar(super::window::menu_bar(app));
	}
}

/// Shows or hides the pane (⌃⌘E); on the phone, pushes the Files page at
/// the focused pane's folder.
pub fn toggle(app: &mut Tern) {
	if super::phone::on(app) {
		phone::open_here(app);
		return;
	}
	let open = !is_open(app);
	set_open(app, open);
	if !open && has_focus(app) {
		app.ui.blur();
		app.render();
		super::stage::focus_grid(app);
	}
	app.render();
}

/// Shows or hides this window's pane.
pub fn set_open(app: &mut Tern, open: bool) {
	app.change_chrome(|c| c.files.open = open);
}

/// ⇧⌘E: hidden → show and focus; shown, unfocused → focus; focused →
/// hide, focus back to the focused block.
pub fn focus(app: &mut Tern) {
	if has_focus(app) {
		set_open(app, false);
		app.ui.blur();
		app.render();
		super::stage::focus_grid(app);
		return;
	}
	set_open(app, true);
	app.render();
	if shows(app) {
		focus_tab(app);
	}
}

/// Shows the pane on `tab` and gives that tab keyboard focus (Focus
/// Changes, Focus Branches & Tags).
pub fn focus_on(app: &mut Tern, tab: FilesTab) {
	show_tab(app, tab);
	if shows(app) {
		focus_tab(app);
	}
}

/// Gives the shown pane keyboard focus, keeping it shown (a move towards it
/// from a block along the stage's edge, `commands::focus_dir`).
pub fn enter(app: &mut Tern) {
	if shows(app) {
		focus_tab(app);
	}
}

/// Gives the cursor row (or the you-are-here folder, or the first row)
/// keyboard focus.
pub fn focus_rows(app: &mut Tern) {
	if !mounted(app) {
		return;
	}
	let cursor = {
		let Some(root) = app.session.files.root() else {
			let body = body(app);
			app.ui.focus(body);
			return;
		};
		let (tree, flat, sel) = root.shown();
		sel.cursor()
			.and_then(|&key| flat.find(tree, key))
			.or_else(|| here(app).and_then(|n| flat.find(tree, n)))
			.or_else(|| (!flat.is_empty()).then_some(0))
	};
	if let Some(i) = cursor {
		if let Some(root) = app.session.files.root_mut() {
			let (_, flat, sel) = root.shown_mut();
			if let Some(row) = flat.get(i)
				&& sel.cursor() != Some(&row.tail)
			{
				sel.select_only(row.tail);
			}
		}
		sync(app);
		if let Some(node) = items(app).and_then(|items| app.ui.item_element(items, i)) {
			app.ui.focus(node);
			scroll_to_focus(app, i, false, false);
		} else {
			let body = body(app);
			app.ui.focus(body);
			scroll_to_focus(app, i, false, true);
		}
	} else {
		let body = body(app);
		app.ui.focus(body);
	}
	sync(app);
}

/// The node of the focused block's directory in the shown root (the
/// you-are-here marker).
pub fn here(app: &Tern) -> Option<NodeIx> {
	let root = app.session.files.root()?;
	let pane = app.session.focused()?;
	if pane.dir.host.is_some() || hosts::host_of(pane.id) != root.key.host || pane.file().is_some() {
		return None;
	}
	let rel = rel_of(&root.key.path, &pane.dir.path)?;
	let (node, exact) = root.tree.nearest(&rel);
	(exact || node != root.tree.root()).then_some(node)
}

/// Brings the pane up to date: shown/hidden, width, the followed root,
/// header, rows and cards.
pub fn sync(app: &mut Tern) {
	let _span = tracing::trace_span!("files_sync").entered();
	filetree::sync_exclusions(&mut app.session);
	// A keyboard tab switch can interrupt a pointer drag.
	if let Some(grip) = app.tree.grip
		&& app.session.tab().map(|t| t.id) != Some(grip.tab)
	{
		app.tree.grip = None;
		app.ui.remove_class(grip.edge, "dragging");
		app.ui.remove_class(app.tree.root, "collapsing");
	}
	let on_phone = super::phone::on(app);
	if on_phone || phone::is_open(app) {
		phone::sync(app);
	}
	if on_phone {
		// The phone's page stands in for the pane, which stays out of sight.
		if mounted(app) && app.tree.open {
			sync_width(app, false);
			let root = app.tree.root;
			app.ui.toggle_class(root, "on", false);
		}
		drag::sync_meta(app);
		if phone::is_open(app) {
			sync_view(app);
		} else {
			filetree::set_shown(&mut app.session, false);
		}
		return;
	}
	let open = is_open(app);
	sync_toggles(app, open);
	band::sync(app);
	filetree::set_shown(&mut app.session, open);
	if !mounted(app) {
		if !open {
			// The stage has already shown its closed layout; the first open should
			// slide.
			let side = app.session.settings.file_tree.side;
			app.tree.place = Some(Place { room: 0, over: false, side });
			drag::sync_meta(app);
			return;
		}
		mount(app);
	}
	if open {
		// First: the root it follows decides whether the pane shows.
		filetree::follow(&mut app.session);
	}
	drag::sync_meta(app);
	let shows = open && !unreadable(app);
	sync_width(app, shows);
	let root = app.tree.root;
	app.ui.toggle_class(root, "on", shows);
	if !shows {
		// No pointer rests on a hidden row, and the keys go back to the
		// block.
		app.tree.hover = None;
		switch::fold(app);
		if has_focus(app) {
			app.ui.blur();
			super::stage::focus_grid(app);
		}
		return;
	}
	sync_view(app);
	rezoom(app);
	auto_reveal(app);
	remember_scroll(app);
	// A pending scroll (a filter's best match, a reveal) goes first, over
	// the new row count, so the rows fill once, where they land.
	if let Some(i) = app.session.files.pending_scroll.take() {
		set_rows_len(app);
		scroll_to(app, i, true);
	}
	sync_rows(app);
	sync_props(app);
	sync_tabs(app);
	// Expansion, scroll and selection go to `files.json` (the store writes
	// 2 s after the last change, off the UI thread).
	let generation = app.session.files.generation;
	let now = app.ui.now;
	if generation != app.tree.saved.0
		&& now - app.tree.saved.1 > 2000.0
		&& !app.session.files.headless
	{
		let body = body(app);
		let scroll = app.ui.node(body).scroll[1] / zoom::factor(app);
		if let Some(root) = app.session.files.root_mut() {
			root.scroll = scroll;
		}
		filetree::save_state(&mut app.session);
		app.tree.saved = (generation, now);
		schedule_flush(app);
	}
}

/// Patches [`FilesPane`] with the current props.
fn sync_props(app: &mut Tern) {
	let root = app.tree.root;
	let props = pane_props(app, in_repo(app));
	app.ui.patch_component::<FilesPane>(root, props);
}

/// Builds the full [`PaneProps`] snapshot for [`FilesPane`].
fn pane_props(app: &mut Tern, in_repo: bool) -> PaneProps {
	let (filter_on, filter_count, filter_clear) = filter_props(app);
	PaneProps {
		head: head_props(app, in_repo),
		filter_on,
		filter_count,
		filter_clear,
		ta_text: app.tree.ta_buf.buffer().to_owned(),
		ta_miss: app.tree.ta_miss,
		renaming: app.tree.ops.is_renaming(),
		card: card_props(app),
	}
}

/// A new font size (or the first show): the pinned stack reads
/// the scroller over the zoom styled last, so this lays out the
/// new one first and restores the scroll offset after layout.
fn rezoom(app: &mut Tern) {
	let z = zoom::factor(app);
	let was = app.tree.zoom;
	if was == z {
		return;
	}
	let (body, top) = (body(app), app.tree.top);
	app.tree.zoom = z;
	set_rows_len(app);
	if was > 0.0 {
		app.ui.after_layout(body, move |doc| {
			doc.set_scroll(body, 0.0, top * z);
			crate::view::defer_tracked(doc, rows::scrolled);
		});
	}
}

/// Gives the rows' virtual container the shown row count at the zoom's
/// [`rows::stride`] (a pending scroll reveals over the new count; a new zoom
/// moves every row).
fn set_rows_len(app: &mut Tern) {
	let len = app
		.session
		.files
		.root()
		.map_or_default(|r| r.shown().1.len());
	let stride = rows::stride(app);
	if let Some(items) = items(app) {
		app.ui
			.set_uniform_items(items, stencil_ui::ItemSelection::Widget, len, stride);
	}
}

/// Keeps the scroll offset per root: saved when another root shows, put
/// back when it returns.
fn remember_scroll(app: &mut Tern) {
	let key = app.session.files.root().map(|r| r.key.clone());
	if key == app.tree.last_root {
		return;
	}
	let body = body(app);
	let z = zoom::factor(app);
	let scroll = app.ui.node(body).scroll[1] / z;
	if let Some(old) = &app.tree.last_root
		&& let Some(r) = app.session.files.roots.iter_mut().find(|r| &r.key == old)
	{
		r.scroll = scroll;
	}
	app.tree.last_root = key;
	// Edits accumulated while a different root was on screen have no
	// previous positions in this viewport.
	let to = app.session.files.root_mut().map_or_default(|r| {
		r.moved.clear();
		r.scroll
	});
	app.ui.set_scroll(body, 0.0, to * z);
	app.tree.sets = rows::Sets::default();
	// Their nodes index the old root's tree.
	app.tree.hover = None;
	app.tree.segment = None;
}

/// Rebuilds the rows when the sort or a view setting changed (hidden,
/// ignored, compact, searching ignored files).
fn sync_view(app: &mut Tern) {
	let wanted = (filetree::view_of(&app.session), app.session.settings.file_tree.search_ignored);
	if app.tree.view_key.is_some_and(|k| k != wanted) {
		filetree::rebuild_rows(&mut app.session);
	}
	app.tree.view_key = Some(wanted);
}

/// Sets the stage's margin on the pane's side: the pane's width while shown
/// (0 when it overlays a narrow stage, or hidden). The pane hangs outside the
/// stage, so it rides the stage's edge: the margin changes at once and the
/// stage's panes give way or grow back from where they stood
/// ([`super::stage::resize_from`]) as the pane slides in or out beside
/// them on their spring. A slide under way turns around from where it
/// shows. A pane shown on the other side now slides in there.
fn sync_width(app: &mut Tern, open: bool) {
	let width = clamp_width(app, width(app));
	let panel = app.ui.viewport.w;
	let over = open && panel - f32::from(width) < NARROW;
	let side = app.session.settings.file_tree.side;
	let want = Place { room: if open && !over { width } else { 0 }, over, side };
	let root = app.tree.root;
	app.ui
		.style(root)
		.var("--ft-w", Length::Px(f32::from(width)));
	if app.session.take_files_landing() {
		// As if the window had opened this way: no old place to slide from.
		app.tree.place = None;
		app.tree.open = open;
	}
	if app.tree.place == Some(want) && app.tree.open == open {
		return;
	}
	let first = app.tree.place.is_none();
	let was_open = app.tree.open;
	let crosses = open && was_open && app.tree.place.is_some_and(|p| p.side != side);
	// A pane away with a sliding tab takes its new place at once.
	let away = come_back(app);
	app.tree.open = open;
	app.tree.place = Some(want);
	let shown = stop_slide(app).filter(|_| !crosses);
	let was = app.ui.rect(app.stage.root()).raw();
	let inspector = super::inspector_dock::stand(app);
	let hides = !open && was_open && !away;
	// Where the pane leaves from: where it shows, else its place before the
	// stage takes its room back (or before it stops floating).
	let from = if hides {
		Some(shown.unwrap_or_else(|| app.ui.rect(app.tree.root).raw()))
	} else {
		None
	};
	let shows = crosses || open && !was_open && !first;
	// The bars' edges glide with the slide ([`glide`]): armed before the
	// room changes, as the next rect read restyles them, and kept through a
	// slide turning around so their glide retargets from where they show;
	// any other change of room lands at once. The slide's end takes it off
	// ([`ride`]).
	glide(app, shows || hides);
	make_room(app, want);
	if crosses {
		// The stage moves without changing size, and its observer places the
		// window corners by where it stands.
		app.ui.renotify_sizes();
	}
	if shows {
		slide_in(app, was, shown);
	} else if let Some(from) = from {
		slide_out(app, was, from);
	}
	// The inspector stands between the panes and a pane on the right.
	if (shows || hides)
		&& let Some(from) = inspector
	{
		super::inspector_dock::ride(app, from, SLIDE_MS);
	}
}

/// Gives the pane its room beside the stage ([`super::stage::make_room`])
/// and floats it over the stage or not. The bars around the pane learn the
/// room too (`--ft-room`, restyling each alone): where the pane runs on to
/// the window's foot, the widget bar spans the stage alone, and tiles' tabs
/// and the session button's hairline before them stand no further left than
/// the cards (the tab bar's `.tb-lead`, files.css), which a pane on the
/// right leaves where they are.
fn make_room(app: &mut Tern, Place { room, over, side }: Place) {
	super::stage::make_room(app);
	let room = f32::from(room);
	let right = side == FilesSide::Right;
	let lead = if right { 0.0 } else { room };
	for (bar, room) in [(super::widgets::bar(app), room), (super::tabbar::lead(app), lead)] {
		app.ui.style(bar).var("--ft-room", Length::Px(room));
	}
	let html = app.ui.root();
	app.ui.toggle_class(html, "ft-over", over);
	app.ui.toggle_class(html, "ft-right", right);
}

/// Stands a pane on the right at the window's edge, the Agent Inspector's
/// `column` px beyond the stage's ([`super::stage::make_room`]): past the
/// column in its own room, over it while it floats.
pub(in crate::view) fn stand_past(app: &mut Tern, column: f32) {
	if !mounted(app) {
		return;
	}
	let right = app.tree.place.is_some_and(|p| p.side == FilesSide::Right);
	let column = if right { column } else { 0.0 };
	// It hangs from the stage's right edge by its left side, floating by its
	// right one (files.css): the margin on that side moves it.
	app.ui
		.style(app.tree.root)
		.set(P::MarginLeft, column)
		.set(P::MarginRight, -column);
}

/// Lets the bars' edges beside the pane ([`make_room`]) glide to a new
/// room on the panes' spring (`.ft-glide`, files.css), or land at once.
fn glide(app: &mut Tern, on: bool) {
	for bar in [super::widgets::bar(app), super::tabbar::lead(app)] {
		app.ui.toggle_class(bar, "ft-glide", on);
	}
}

/// Slides the shown pane into its room beside the stage's panes giving way
/// from the stage's old box `was` (viewport px), its edge on theirs: from
/// where it shows (`shown`, a slide out turning around), else from their
/// old edge, else (the stage kept its box: a narrow stage it floats over,
/// a carousel that settled) in from the window's edge. Its parts arrive
/// one after another (`.enter`, files.css); a pane turning around shows
/// them already.
fn slide_in(app: &mut Tern, was: Rect, shown: Option<Rect>) {
	let node = app.tree.root;
	// Laid out where it lands ([`sync`] keeps it on).
	app.ui.add_class(node, "on");
	let to = app.ui.rect(node).raw();
	let now = app.ui.rect(app.stage.root()).raw();
	// How far the stage's edge beside the pane moved, and where the pane
	// stands just outside the window.
	let (dx, outside) = match app.session.settings.file_tree.side {
		FilesSide::Left => (now.x - was.x, -to.w),
		FilesSide::Right => (now.max().x - was.max().x, app.ui.viewport.w),
	};
	let from = shown.unwrap_or_else(|| {
		if dx.abs() < 0.5 {
			Rect::new(outside, to.y, to.w, to.h)
		} else {
			to.translate(-dx, 0.0)
		}
	});
	if shown.is_none() {
		app.ui.add_class(node, "enter");
	}
	super::stage::resize_from(app, was, SLIDE_MS);
	ride(app, from, to, false);
}

/// Slides the hidden pane out from `from` (viewport px) beside the stage's
/// panes growing into its room from the stage's old box `was`, its edge on
/// theirs, fading. Hits pass through the leaving pane: `inert`, not
/// `pointer-events`, which every element under it inherits (restyling them
/// all twice).
fn slide_out(app: &mut Tern, was: Rect, from: Rect) {
	let node = app.tree.root;
	let to = app.ui.rect(node).raw();
	app.ui.add_class(node, "leave");
	app.ui.set_attr(node, "inert", true);
	super::stage::resize_from(app, was, SLIDE_MS);
	ride(app, from, to, true);
}

/// Has the pane travel from `from` into its place `to` (viewport px) on
/// the stage's spring and keeps the slide until it lands: then a pane
/// sliding in stands with its parts arrived, one sliding out goes, and the
/// bars' edges, gliding beside it ([`glide`]), stop gliding.
fn ride(app: &mut Tern, from: Rect, to: Rect, out: bool) {
	let node = app.tree.root;
	let travel =
		flip_spring(&mut app.ui, node, from, to, super::stage::glide_spring(SLIDE_MS), Fill::None);
	let ms = travel.map_or(0.0, |(_, ms)| ms);
	let ms = if out { ms } else { ms.max(ENTER_MS) };
	let end = app.ui.after_for(node, ms, move |doc| {
		doc.emit(node, TreeAction::SlideEnd);
	});
	app.tree.slide = Some(Slide { anim: travel.map(|(anim, _)| anim), end, out });
}

/// Ends the active slide once its timer fires.
fn end_slide(app: &mut Tern) {
	app.tree.slide = None;
	let node = app.tree.root;
	app.ui.remove_class(node, "enter");
	app.ui.remove_class(node, "leave");
	app.ui.remove_attr(node, "inert");
	glide(app, false);
}

/// Stops the slide under way where the pane shows, returning that place
/// (viewport px; `None`: no slide, or one that had arrived).
fn stop_slide(app: &mut Tern) -> Option<Rect> {
	let slide = app.tree.slide.take()?;
	let node = app.tree.root;
	let shown = presented(&app.ui, node).map(|p| p.rect);
	app.ui.cancel_timer_for(node, slide.end);
	if let Some(anim) = slide.anim {
		app.ui.anim_cancel(anim);
	}
	app.ui.remove_class(node, "enter");
	app.ui.remove_class(node, "leave");
	app.ui.remove_attr(node, "inert");
	shown
}

/// Places the pane anew after the stage resized ([`super::stage`]'s size
/// observer).
///
/// The window may have crossed [`NARROW`] or moved the width's cap
/// ([`clamp_width`]): the pane pushes the stage or floats over it, at once.
/// A change of room resizes the stage again, which then finds it in place.
pub fn stage_resized(app: &mut Tern) {
	if mounted(app) && !super::phone::on(app) {
		let open = shows(app);
		sync_width(app, open);
	}
}

/// The room the pane takes at the stage's left and right (px).
///
/// Its width on its side while shown, 0 while hidden or floating over a
/// narrow stage. A tab on the stage's carousel is the stage and this room
/// ([`super::stage`]).
pub fn room(app: &Tern) -> (f32, f32) {
	app.tree.place.map_or((0.0, 0.0), |p| match p.side {
		FilesSide::Left => (f32::from(p.room), 0.0),
		FilesSide::Right => (0.0, f32::from(p.room)),
	})
}

/// Takes the pane away with the tab sliding out on the carousel.
///
/// Its node, for the stage to slide out with that tab's panes, while it
/// shows in its room; `None` otherwise. A pane already away (an earlier
/// slide took it) stays out of sight. It comes back on [`land`].
pub fn depart(app: &mut Tern) -> Option<NodeId> {
	let node = app.tree.root;
	if app.tree.away {
		app.ui.add_class(node, "away");
		return None;
	}
	if !mounted(app) || !app.tree.open || app.tree.slide.as_ref().is_some_and(|s| s.out) {
		return None;
	}
	stop_slide(app);
	// A slide it cut short lands the bars' edges too.
	glide(app, false);
	app.tree.away = true;
	app.ui.set_attr(node, "inert", true);
	Some(node)
}

/// Brings the pane back once the carousel settles ([`depart`]): it slides
/// into its room from the window's edge.
pub fn land(app: &mut Tern) {
	if come_back(app) {
		let was = app.ui.rect(app.stage.root()).raw();
		slide_in(app, was, None);
	}
}

/// Ends the pane's time [`away`](depart), in place at once; whether it was
/// away.
fn come_back(app: &mut Tern) -> bool {
	if !std::mem::take(&mut app.tree.away) {
		return false;
	}
	let node = app.tree.root;
	app.ui.remove_class(node, "away");
	app.ui.remove_attr(node, "inert");
	true
}

/// `width` within [`MIN_TREE_WIDTH`]…min([`MAX_TREE_WIDTH`], 45% of the
/// window).
fn clamp_width(app: &Tern, width: u16) -> u16 {
	let max = (app.ui.viewport.w * 0.45).max(f32::from(MIN_TREE_WIDTH)) as u16;
	width.clamp(MIN_TREE_WIDTH, MAX_TREE_WIDTH.min(max))
}

/// The active tab's Files width (px), following its edge during a drag.
pub fn width(app: &Tern) -> u16 {
	app.tree
		.grip
		.map_or_else(|| app.session.files_width(), |grip| grip.width)
}

/// Keeps a new width for this tab.
fn set_width(app: &mut Tern, width: u16) {
	app.session.set_files_width(width);
	app.render();
}

/// A drag of the pane's edge, whose width is kept on release.
#[derive(Clone, Copy)]
struct Grip {
	/// The tab and edge where the drag began.
	tab:   u64,
	edge:  NodeId,
	/// Where the pointer took the edge (viewport px).
	x:     f32,
	/// The width it started from.
	from:  u16,
	/// The width now.
	width: u16,
}

/// Starts dragging the pane's edge.
fn grip_down(app: &mut Tern, edge: NodeId, x: f32) {
	let Some(tab) = app.session.tab().map(|t| t.id) else {
		return;
	};
	app.ui.add_class(edge, "dragging");
	let from = clamp_width(app, app.session.files_width());
	app.tree.grip = Some(Grip { tab, edge, x, from, width: from });
}

/// Follows the pointer with the pane's edge.
fn grip_move(app: &mut Tern, x: f32) {
	let Some(grip) = app.tree.grip else {
		return;
	};
	let raw = f32::from(grip.from)
		+ match app.session.settings.file_tree.side {
			FilesSide::Left => x - grip.x,
			FilesSide::Right => grip.x - x,
		};
	// Past half the minimum the edge lets go (Finder, VS Code): the pane
	// dims at its minimum and hides on release; dragging back keeps it.
	let collapsing = raw < f32::from(MIN_TREE_WIDTH) / 2.0;
	let root = app.tree.root;
	app.ui.toggle_class(root, "collapsing", collapsing);
	let width = clamp_width(app, raw.round().max(0.0) as u16);
	app.tree.grip = Some(Grip { width, ..grip });
	sync_width(app, true);
}

/// Ends the drag and keeps the width.
fn grip_up(app: &mut Tern) {
	let Some(grip) = app.tree.grip.take() else {
		return;
	};
	app.ui.remove_class(grip.edge, "dragging");
	let root = app.tree.root;
	if app.ui.has_class(root, "collapsing") {
		app.ui.remove_class(root, "collapsing");
		// Reopening brings back the width the drag started from.
		toggle(app);
		return;
	}
	if grip.width != grip.from {
		set_width(app, grip.width);
	}
}

/// The header (root name, host chip, pin) and footer props.
fn head_props(app: &Tern, in_repo: bool) -> HeadProps {
	let files = &app.session.files;
	let header_tabs = band::in_header(app);
	let view_tabs = band::holds(app);
	let plugins = app.plugins.files_buttons().to_vec();
	let tab = tab(app);
	let Some(root) = files.root() else {
		let pending = files.resolving_dir().map(|d| {
			d.file_name()
				.map_or_else(|| d.display().to_string(), |n| n.to_string_lossy().into_owned())
		});
		return HeadProps {
			has_root: false,
			name: pending.clone().unwrap_or_default(),
			pending: pending.is_some(),
			plugins,
			tab,
			in_repo,
			header_tabs,
			view_tabs,
			..HeadProps::default()
		};
	};
	let host = app.session.host(root.key.host);
	let pinned = app
		.session
		.tab()
		.is_some_and(|t| files.pins.contains_key(&t.id));
	HeadProps {
		has_root: true,
		name: root
			.key
			.path
			.file_name()
			.map_or_else(|| root.key.path.display().to_string(), |n| n.to_string_lossy().into_owned()),
		pending: false,
		host: host
			.filter(|h| !h.is_local())
			.map_or_default(|h| h.name.clone()),
		pinned,
		selected: root.shown().2.len(),
		live: root.live,
		offline: host
			.is_some_and(|h| !matches!(h.link.state, crate::session::hosts::HostState::Connected)),
		unreported: app
			.session
			.focused()
			.is_some_and(|p| p.body.is_program() && !p.dir.reported),
		plugins,
		tab,
		in_repo,
		header_tabs,
		view_tabs,
	}
}

/// Where root name `name`'s tail starts, the part the header keeps whole
/// when it cuts the name in its middle: its last word with the separator
/// before it (`-git` of `tern-files-git`) when that is 3 to 10 characters,
/// else its last 6; none for a name under 12 characters, cut at its end.
fn name_tail(name: &str) -> Option<usize> {
	let chars = name.chars().count();
	if chars < 12 {
		return None;
	}
	let word = name
		.rfind(['-', '_', '.', ' '])
		.filter(|&at| (3..=10).contains(&name[at..].chars().count()));
	word.or_else(|| name.char_indices().nth(chars - 6).map(|(at, _)| at))
}

/// The pane as a plugin's header button sees it: the folder shown and its
/// host, the selection (else the cursor row) and the tab.
fn plugin_input(app: &Tern) -> crate::plugins::FilesInput {
	let root = app.session.files.root();
	crate::plugins::FilesInput {
		root:      root.map(|r| r.key.path.to_string_lossy().into_owned()),
		host:      root
			.and_then(|r| app.session.host(r.key.host))
			.map_or_default(|h| h.name.clone()),
		selection: ops::selection(app).map_or_default(|(_, paths)| {
			paths
				.iter()
				.map(|p| p.to_string_lossy().into_owned())
				.collect()
		}),
		tab:       match tab(app) {
			FilesTab::Files => "files",
			FilesTab::Changes => "changes",
			FilesTab::Refs => "refs",
		},
	}
}

/// The filter row state: `(shown, count_text, clear_input)`.
fn filter_props(app: &Tern) -> (bool, String, bool) {
	let input = input_node(app);
	let info = app
		.session
		.files
		.root()
		.and_then(|r| r.filter.as_ref())
		.map(|f| {
			if !f.done && f.indexed > 0 {
				stencil_i18n::tr!(
					"files_carly.files_mod.indexing_count",
					count = compact_count(f.indexed)
				)
			} else if f.answered {
				f.visible.to_string()
			} else {
				String::new()
			}
		});
	let focused = app.ui.focused() == Some(input);
	let on = focused || info.is_some() || app.tree.filter_on;
	let clear = info.is_none() && !focused;
	(on, info.unwrap_or_default(), clear)
}

/// `212k` for 212 345.
fn compact_count(n: u32) -> String {
	if n >= 1_000_000 {
		format!("{:.1}M", f64::from(n) / 1e6)
	} else if n >= 10_000 {
		format!("{}k", n / 1000)
	} else {
		n.to_string()
	}
}

/// Reconcile the viewport and pinned cursor, never the entire tree.
fn sync_rows(app: &mut Tern) {
	let _span = tracing::trace_span!("file_rows").entered();
	let keyed = app.tree.keyed;
	let motion = app.session.files.root_mut().and_then(|root| {
		let moved = std::mem::take(&mut root.moved);
		if keyed || root.filtering() {
			None
		} else {
			rows::Motion::new(moved)
		}
	});
	rows::fill(app, motion);
	rows::path(app);
}

/// The least time (ms) skeleton rows stay once they show.
const SKELETON_HOLD_MS: f64 = 300.0;

/// The state card over the body: loading skeleton, empty, nothing to
/// follow, no match.
fn card_props(app: &mut Tern) -> CardProps {
	/// The skeleton rows' delay (files.css `.ft-skel`), so a quick listing
	/// never flashes them.
	const SKELETON_DELAY_MS: f64 = 120.0;
	let files = &app.session.files;
	let card = match files.root() {
		// A folder is chosen and its project is on its way: loading, not
		// "No folder".
		None if files.resolving_dir().is_some() => CardProps::Loading,
		None => CardProps::Nothing,
		// The pane slides away from it on the Files tab ([`unreadable`]);
		// the git tabs cover the card.
		Some(r) if r.failed() => CardProps::None,
		Some(r) if !r.loaded() => CardProps::Loading,
		Some(r)
			if r
				.filter
				.as_ref()
				.is_some_and(|f| f.answered && f.visible == 0 && f.done) =>
		{
			CardProps::NoMatch(r.filter.as_ref().map_or_default(|f| f.query.clone()))
		},
		Some(r) if r.flat.is_empty() && !r.filtering() => CardProps::Empty,
		Some(_) => CardProps::None,
	};
	let now = app.ui.now;
	let was_loading = app.tree.loading_at.is_some();
	if was_loading && !matches!(card, CardProps::Loading) {
		// A skeleton that has shown stays long enough to read as a state,
		// not a flicker; a sync after the hold swaps it.
		let shown = app
			.tree
			.loading_at
			.map_or(f64::MAX, |at| now - at - SKELETON_DELAY_MS);
		if shown > 0.0 && shown < SKELETON_HOLD_MS {
			let root = app.tree.root;
			app.ui.debounce(root, SKELETON_HOLD_MS - shown, move |doc| {
				doc.emit(root, TreeAction::SyncCard);
			});
			return CardProps::Loading;
		}
	}
	if matches!(card, CardProps::Loading) {
		if !was_loading {
			app.tree.loading_at = Some(now);
		}
	} else {
		app.tree.loading_at = None;
	}
	card
}

/// Scrolls row `i` into view (centered when it is more than a page away).
pub fn scroll_to(app: &mut Tern, i: usize, center: bool) {
	scroll_to_focus(app, i, center, false);
}

/// Scrolls row `i` into view after layout, optionally moving keyboard focus
/// onto its row element.
pub(super) fn scroll_to_focus(app: &mut Tern, i: usize, center: bool, focus: bool) {
	let Some(items) = items(app) else {
		return;
	};
	if i >= app.ui.items_len(items) {
		return;
	}
	let body = body(app);
	app.ui.after_layout(items, move |doc| {
		if !doc.contains(items) || i >= doc.items_len(items) {
			return;
		}
		let v = vrows::visible(doc, items, body);
		let far = i + v.len() < v.start || i > v.end + v.len();
		let block = if center && far {
			ScrollBlock::Center
		} else {
			ScrollBlock::Nearest
		};
		doc.reveal_item(items, i, block);
		doc.emit(items, TreeAction::RevealDone { row: i, focus });
	});
}

/// Finishes a layout-deferred scroll: clears the pinned path line, updates it
/// and the name field, and optionally moves focus to the revealed row.
fn reveal_done(app: &mut Tern, i: usize, focus: bool) {
	clear_path(app, i);
	rows::scrolled(app);
	ops::place(app);
	if focus {
		app.ui.settle_items();
		if let Some(node) = items(app).and_then(|items| app.ui.item_element(items, i)) {
			app.ui.focus(node);
		}
	}
}

/// Rows under the path line are hidden: brings row `i` out below it,
/// unless the line names it (the line comes and goes as the body scrolls,
/// so this settles in a step or two).
fn clear_path(app: &mut Tern, i: usize) {
	let Some(root) = app.session.files.root() else {
		return;
	};
	let flat = root.shown().1;
	let body = body(app);
	let row_h = stencil_kit::TREE_ROW;
	let top = i as f32 * row_h;
	let z = zoom::factor(app);
	for _ in 0..3 {
		let scroll = app.ui.node(body).scroll[1] / z;
		let named = rows::folders(flat, scroll, row_h, app.tree.ops.naming());
		let bottom = if named.is_empty() { 0.0 } else { row_h };
		if named.contains(&i) || top >= scroll + bottom - 0.5 {
			return;
		}
		app.ui.set_scroll(body, 0.0, (top - bottom).max(0.0) * z);
	}
}

/// Opens a file row (`how` per the gesture) or toggles a folder row. A
/// glimpse opens from the pane, whose presses leave it open
/// ([`super::glimpse::set_invoker`]); `focus_editor` focuses it.
pub fn activate(app: &mut Tern, i: usize, how: file::Where, focus_editor: bool) {
	let Some((host, path, dir)) = row_path(app, i) else {
		return;
	};
	if dir {
		input::toggle_row(app, i, false);
		return;
	}
	if how == file::Where::Glimpse {
		super::glimpse::set_invoker(app, app.tree.root);
	}
	let open = file::Open::new(FileRef { host, path }, how);
	let opened = file::open_from(app, open, crate::plugins::Origin::Files).block();
	match opened {
		Some(id) if focus_editor && how == file::Where::Glimpse => {
			app.session.focus(id);
			app.render();
		},
		Some(_) if !focus_editor => focus_rows(app),
		_ => {},
	}
}

/// Row `i`, a file, shows in the glimpse when one shows a file (the cursor
/// moving through the tree with a file glimpsed).
pub fn follow_glimpse(app: &mut Tern, i: usize) {
	if file::glimpsed(app).is_some() && matches!(row_path(app, i), Some((_, _, false))) {
		activate(app, i, file::Where::Glimpse, false);
	}
}

/// Row `i`'s host, absolute path (its chain's last folder) and whether it
/// is a folder.
pub fn row_path(app: &Tern, i: usize) -> Option<(hosts::HostId, PathBuf, bool)> {
	let root = app.session.files.root()?;
	let (tree, flat, _) = root.shown();
	let row = flat.get(i)?;
	let node = match app.tree.segment {
		Some((tail, k)) if tail == row.tail && !root.filtering() => row.segment(tree, k),
		_ => row.tail,
	};
	Some((root.key.host, root.abs(&tree.rel(node)), tree.kind(node).is_dir()))
}

/// Toggles the active tab's pin (pinning the shown root).
pub fn toggle_pin(app: &mut Tern) {
	let Some(tab) = app.session.tab().map(|t| t.id) else {
		return;
	};
	if app.session.files.pins.contains_key(&tab) {
		filetree::pin(&mut app.session, None);
	} else if let Some(key) = app.session.files.root().map(|r| r.key.clone()) {
		filetree::pin(&mut app.session, Some(key));
	}
	app.render();
}

/// Collapses every folder (⌘←).
pub fn collapse_all(app: &mut Tern) {
	let view = filetree::view_of(&app.session);
	if let Some(root) = app.session.files.root_mut() {
		root.filter = None;
		let mut stack = vec![root.tree.root()];
		while let Some(at) = stack.pop() {
			for j in 0..root.tree.kids(at).len() {
				let kid = root.tree.kids(at)[j];
				if root.tree.is_open(kid) {
					root.tree.set_open(kid, false);
					stack.push(kid);
				}
			}
		}
		root.rebuild(view);
		root.sel.clear();
	}
	app.session.files.generation += 1;
	app.render();
}

/// Picks a local folder and pins it (Open folder…). An empty session shows
/// the folder itself, even one inside the shown tree, and its next tab starts
/// there.
pub fn open_folder(app: &mut Tern) {
	let dialog = stencil_window::system::OpenDialog {
		title: Some(stencil_i18n::tr!("files_carly.files_mod.open_folder_2").into_owned()),
		button: Some(stencil_i18n::tr!("files_carly.files_mod.open").into_owned()),
		pick: stencil_window::system::Pick::Directories,
		..stencil_window::system::OpenDialog::default()
	};
	app.system
		.open_dialog_then(dialog, |app: &mut Tern, result| {
			if let stencil_window::system::DialogResult::Open { files, .. } = result
				&& let Some(path) = files.into_iter().next()
			{
				let dir = FileRef { host: hosts::LOCAL, path };
				if app.session.tab().is_none() {
					app.session.start_empty_in(&dir.path);
					let key = RootKey { host: dir.host, path: dir.path.clone() };
					filetree::pin(&mut app.session, Some(key));
				}
				open_dir(app, &dir);
			}
		});
}

/// Shows directory `dir` in the tree: revealed and selected when it is
/// under the shown root, else pinned as the tab's root (a directory given
/// to `view::file::open`, Open folder…). An excluded directory has no row
/// to reveal, so it is pinned too.
pub fn open_dir(app: &mut Tern, dir: &FileRef) {
	set_open(app, true);
	filetree::set_tab(&mut app.session, FilesTab::Files);
	let under = app.session.files.root().and_then(|r| {
		filetree::under_root(r, dir.host, &dir.path).filter(|rel| !r.tree.excludes_path(rel))
	});
	match under {
		Some(rel) if !rel.is_empty() => filetree::reveal(&mut app.session, rel, true),
		Some(_) => {},
		None => {
			filetree::pin(&mut app.session, Some(RootKey { host: dir.host, path: dir.path.clone() }));
		},
	}
	app.render();
	focus_rows(app);
}

/// Reveals the active editor block's file (`focus`: and focuses the
/// tree); auto-reveal passes `false`.
pub fn reveal_active(app: &mut Tern, focus: bool) {
	let Some(file) = app.session.active_file() else {
		return;
	};
	reveal_path(app, file.host, &file.path, focus);
}

/// Reveals the focused block's directory (Files: Reveal directory).
pub fn reveal_cwd(app: &mut Tern) {
	let Some(pane) = app.session.focused() else {
		return;
	};
	let (host, dir) = (hosts::host_of(pane.id), pane.dir.path.clone());
	reveal_path(app, host, &dir, true);
}

/// Reveals `path` on `host` when it is under the shown root; when it is
/// excluded or outside a pinned root, says so.
fn reveal_path(app: &mut Tern, host: hosts::HostId, path: &Path, focus: bool) {
	set_open(app, true);
	if focus {
		filetree::set_tab(&mut app.session, FilesTab::Files);
	}
	app.render();
	let root = app.session.files.root();
	let under = root.and_then(|r| filetree::under_root(r, host, path));
	let excluded = root
		.zip(under.as_ref())
		.is_some_and(|(r, rel)| r.tree.excludes_path(rel));
	match under {
		Some(_) if excluded => {
			if focus {
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Info,
					&stencil_i18n::tr!("files_carly.files_mod.excluded_from_the_pane"),
					&stencil_i18n::tr!("prefs.files.exclude_files"),
				);
			}
		},
		Some(rel) => {
			filetree::reveal(&mut app.session, rel, focus);
			app.render();
			if focus {
				focus_rows(app);
			}
		},
		None if focus => {
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Info,
				&stencil_i18n::tr!("files_carly.files_mod.outside_the_pinned_folder"),
				&stencil_i18n::tr!("files_carly.files_mod.files_pin_folder_follow_block_unpins_it"),
			);
		},
		None => {},
	}
}

/// Auto-reveal: the active editor block's file changed (checked on every
/// sync, so a click into another editor block reveals at once).
fn auto_reveal(app: &mut Tern) {
	if !app.session.settings.file_tree.reveal || has_focus(app) {
		return;
	}
	let Some(file) = app.session.active_file() else {
		return;
	};
	if app.tree.revealed.as_ref() == Some(&file) {
		return;
	}
	app.tree.revealed = Some(file.clone());
	let Some(root) = app.session.files.root() else {
		return;
	};
	let Some(rel) = filetree::under_root(root, file.host, &file.path) else {
		return;
	};
	// Not into ignored folders, nor ones collapsed in the last 2 s.
	let (node, _) = root.tree.nearest(&rel);
	let mut at = node;
	while at != NodeIx::NONE && at != root.tree.root() {
		if root
			.tree
			.flags(at)
			.has(stencil_files::listing::Flags::IGNORED)
			|| root
				.collapsed_at
				.get(&at)
				.is_some_and(|&t| app.ui.now - t < 2000.0)
		{
			return;
		}
		at = root.tree.parent(at);
	}
	filetree::reveal(&mut app.session, rel, false);
}

/// Applies the engines' answers; re-syncs only the pane (and the blocks
/// that follow a moved or trashed file).
pub fn poll(app: &mut Tern) {
	let _span = tracing::trace_span!("files_poll").entered();
	let start = stencil_window::perf::thread_cpu_ms();
	let answer = |app: &Tern| {
		let filter = app.session.files.root().and_then(|r| r.filter.as_ref());
		filter.map(|f| (f.generation, f.answered, f.visible, f.indexed, f.done))
	};
	let before = answer(app);
	let Some(effects) = filetree::poll(&mut app.session) else {
		return;
	};
	let mut render = false;
	for effect in effects {
		match effect {
			Effect::Toast { text, sub, error, undo } => {
				ops::toast(app, &text, &sub, error, undo);
			},
			Effect::Scroll(i) => app.session.files.pending_scroll = Some(i),
			Effect::Restored => {
				if let Some(body) = part(&app.ui, app.tree.root, &["ft-main", "ft-body"]) {
					let to = app.session.files.root().map_or_default(|r| r.scroll) * zoom::factor(app);
					app.ui.set_scroll(body, 0.0, to);
				}
			},
			Effect::Moved(host, from, to) => {
				file::moved(app, &FileRef { host, path: from }, &FileRef { host, path: to });
				render = true;
			},
			Effect::Removed(host, path) => {
				file::removed(app, &FileRef { host, path });
				render = true;
			},
			Effect::Preview(host, path) => {
				file::open(app, file::Open::new(FileRef { host, path }, file::Where::Preview));
				render = true;
			},
			Effect::Rename(path) => ops::rename_path(app, &path),
		}
	}
	if render {
		app.render();
	} else if (mounted(app) && is_open(app)) || phone::is_open(app) {
		sync(app);
	}
	if let Some(now) = answer(app)
		&& now.1
		&& Some(now) != before
	{
		app.tree.apply_ms = stencil_window::perf::thread_cpu_ms() - start;
	}
}

/// Asks for a closed folder's listing when the pointer rests on it
/// (hover prefetch hides one round trip).
pub fn prefetch(app: &mut Tern, node: NodeIx) {
	let Some(root) = app.session.files.root() else {
		return;
	};
	// The folder may have gone since the hover (a re-listing freed it).
	if root.filtering()
		|| !root.tree.is_live(node)
		|| root.tree.load(node) != Load::Unloaded
		|| !root.tree.kind(node).is_dir()
	{
		return;
	}
	app.session.files.list(node, Prio::Prefetch);
}

#[cfg(all(test, native))]
mod tests {
	use super::*;
	use crate::{
		session::Session,
		settings::{FilesLayout, FilesSort, Settings},
	};

	#[test]
	fn each_window_shows_or_hides_its_own_pane() {
		let window =
			|settings: Settings| Tern::new(Session::new(settings, std::env::temp_dir(), true));
		// Headless sessions don't publish their saves: do it for them.
		let toggled = |app: &mut Tern, other: &mut Tern| {
			toggle(app);
			crate::settings::publish(&app.session.settings);
			assert!(other.session.follow_saved().is_some(), "the other window takes the save on");
		};
		let (mut a, mut b) = (window(Settings::default()), window(Settings::default()));

		filetree::set_tab(&mut a.session, FilesTab::Refs);
		toggled(&mut a, &mut b);
		assert_eq!((is_open(&a), is_open(&b)), (true, false));
		assert_eq!(a.session.window_chrome().files_tab, Some(FilesTab::Refs));
		assert_eq!(b.session.window_chrome().files_tab, None);
		let fresh = window(a.session.settings.clone());
		assert!(is_open(&fresh), "a new window starts open");
		assert_eq!(fresh.session.window_chrome().files_tab, None);

		toggled(&mut b, &mut a);
		toggled(&mut a, &mut b);
		assert_eq!((is_open(&a), is_open(&b)), (false, true));
	}

	#[test]
	fn each_window_sorts_its_own_pane_and_each_tab_keeps_its_width() {
		let window = || {
			let mut settings = Settings::default();
			settings.file_tree.open = true;
			let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
			app.ui.set_viewport(1280.0, 800.0, 1.0);
			app.render();
			app.ui.update(0.0);
			app
		};
		let drag = |app: &mut Tern, by: f32| {
			let pane = app.tree.root;
			grip_down(app, pane, 500.0);
			grip_move(app, 500.0 + by);
			grip_up(app);
			app.ui.update(0.0);
		};
		let pane_width = |app: &mut Tern| app.ui.rect(app.tree.root).raw().w;
		let (mut a, mut b) = (window(), window());
		let (kept, sorted) = (b.session.window_chrome().files, filetree::view_of(&b.session));
		let shown = pane_width(&mut b);

		drag(&mut a, 60.0);
		a.change_chrome(|c| {
			(c.files.sort, c.files.descending) = (FilesSort::Modified, true);
		});
		crate::settings::publish(&a.session.settings);
		assert!(b.session.follow_saved().is_some(), "the other window takes the save on");
		b.render();
		b.ui.update(0.0);
		assert_eq!(a.session.window_chrome().files, FilesLayout {
			sort: FilesSort::Modified,
			descending: true,
			..kept
		});
		assert_eq!((pane_width(&mut a), pane_width(&mut b)), (shown + 60.0, shown));
		assert_eq!((b.session.window_chrome().files, filetree::view_of(&b.session)), (kept, sorted));

		toggle(&mut b);
		let fresh = Tern::new(Session::new(b.session.settings.clone(), std::env::temp_dir(), true));
		assert!(!is_open(&fresh));
		assert_eq!(fresh.session.window_chrome().files, FilesLayout {
			open: false,
			..a.session.window_chrome().files
		});

		// Dragged shut, it comes back as wide as it was.
		drag(&mut a, -500.0);
		assert!(!is_open(&a));
		toggle(&mut a);
		assert_eq!(width(&a), kept.width + 60);

		// Even tabs following the same directory resize independently.
		a.session.new_tab_in(std::env::temp_dir());
		a.render();
		a.ui.update(0.0);
		assert_eq!(pane_width(&mut a), shown);
		drag(&mut a, 100.0);
		assert_eq!(pane_width(&mut a), shown + 100.0);
		a.session.select_tab(0);
		a.render();
		a.ui.update(0.0);
		assert_eq!(pane_width(&mut a), shown + 60.0);
		drag(&mut a, 20.0);
		assert_eq!(pane_width(&mut a), shown + 80.0);
		a.session.select_tab(1);
		a.render();
		a.ui.update(0.0);
		assert_eq!(pane_width(&mut a), shown + 100.0);
	}

	/// A window `width` px wide whose Files pane shows on `side`, at rest.
	fn shown(side: FilesSide, width: f32) -> Tern {
		let mut settings = Settings::default();
		settings.file_tree.open = true;
		settings.file_tree.side = side;
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.ui.set_viewport(width, 800.0, 1.0);
		app.render();
		app.ui.update(0.0);
		app.ui.update(1000.0);
		app
	}

	/// The stage's box and the pane's.
	fn boxes(app: &mut Tern) -> (Rect, Rect) {
		(app.ui.rect(app.stage.root()).raw(), app.ui.rect(app.tree.root).raw())
	}

	#[test]
	fn the_pane_takes_its_room_from_the_stage_on_its_side() {
		let mut app = shown(FilesSide::Left, 1280.0);
		let (stage, pane) = boxes(&mut app);
		assert!((pane.max().x - stage.x).abs() < 0.5, "left of the stage: {pane:?}, {stage:?}");
		assert!((stage.max().x - 1280.0).abs() < 8.0, "the stage keeps its right: {stage:?}");

		let mut app = shown(FilesSide::Right, 1280.0);
		let (stage, pane) = boxes(&mut app);
		assert!((stage.max().x - pane.x).abs() < 0.5, "right of the stage: {stage:?}, {pane:?}");
		assert!((pane.max().x - 1280.0).abs() < 8.0, "at the window's edge: {pane:?}");
		assert!(stage.x < 8.0, "the stage keeps its left: {stage:?}");
	}

	#[test]
	fn a_pane_on_the_right_slides_in_from_that_edge() {
		let mut app = shown(FilesSide::Right, 1280.0);
		toggle(&mut app);
		app.ui.update(2000.0);
		toggle(&mut app);
		app.ui.update(2000.0);
		let (_, start) = boxes(&mut app);
		app.ui.update(2100.0);
		let (_, mid) = boxes(&mut app);
		app.ui.update(3000.0);
		let (_, end) = boxes(&mut app);
		assert!(start.x > mid.x && mid.x > end.x, "{start:?} → {mid:?} → {end:?}");
	}

	#[test]
	fn a_shown_pane_crosses_to_the_other_side_and_gives_its_room_back() {
		let mut app = shown(FilesSide::Left, 1280.0);
		let (_, left) = boxes(&mut app);
		app.session.settings.file_tree.side = FilesSide::Right;
		app.render();
		app.ui.update(1000.0);
		app.ui.update(2000.0);
		let (stage, right) = boxes(&mut app);
		assert!((right.w - left.w).abs() < 0.5, "{left:?} → {right:?}");
		assert!(stage.x < 8.0 && (stage.max().x - right.x).abs() < 0.5, "{stage:?}, {right:?}");
	}

	#[test]
	fn a_narrow_window_floats_the_pane_from_its_side() {
		for side in [FilesSide::Left, FilesSide::Right] {
			let mut app = shown(side, 700.0);
			let (stage, pane) = boxes(&mut app);
			assert!(app.ui.has_class(app.ui.root(), "ft-over"));
			assert!(stage.w > 680.0, "{side:?}: the stage keeps its width: {stage:?}");
			let gap = match side {
				FilesSide::Left => pane.x,
				FilesSide::Right => 700.0 - pane.max().x,
			};
			assert!(gap.abs() < 8.0, "{side:?}: {gap}px from the window's edge");
		}
	}

	#[test]
	fn dragging_the_edge_into_the_stage_widens_the_pane() {
		for (side, into) in [(FilesSide::Left, 40.0), (FilesSide::Right, -40.0)] {
			let mut app = shown(side, 1280.0);
			let grip = app.ui.query_all(".ft-grip").unwrap()[0];
			let before = app.session.files_width();
			let x = app.ui.rect(grip).raw().center().x;
			grip_down(&mut app, grip, x);
			grip_move(&mut app, x + into);
			let (stage, pane) = boxes(&mut app);
			grip_up(&mut app);
			assert_eq!(app.session.files_width(), before + 40, "{side:?}");
			let seam = match side {
				FilesSide::Left => stage.x - pane.max().x,
				FilesSide::Right => pane.x - stage.max().x,
			};
			assert!(seam.abs() < 0.5, "{side:?}: the edge follows the pointer, {seam}px off");
		}
	}

	#[test]
	fn first_open_slides_but_restoring_an_open_pane_does_not() {
		for restored in [false, true] {
			let mut settings = Settings::default();
			settings.file_tree.open = restored;
			let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
			app.ui.update(0.0);
			if !restored {
				toggle(&mut app);
				app.ui.update(0.0);
			}
			let pane = app.tree.root;
			let start = app.ui.rect(pane).raw();
			app.ui.update(100.0);
			let mid = app.ui.rect(pane).raw();
			app.ui.update(1000.0);
			let end = app.ui.rect(pane).raw();
			assert!(end.w > 0.0 && end.center().x > 0.0, "Files should land on screen: {end:?}");
			if restored {
				assert_eq!(start.x, end.x);
				assert_eq!(mid.x, end.x);
			} else {
				assert!(
					start.x < mid.x && mid.x < end.x,
					"Files should slide: {start:?} → {mid:?} → {end:?}"
				);
			}
		}
	}

	/// A launch draws the window before its saved structure comes: what that
	/// says of the pane shows in one frame, and only toggles slide.
	#[test]
	fn a_saved_pane_that_comes_after_the_first_frame_lands_at_once() {
		for open in [true, false] {
			let mut settings = Settings::default();
			settings.file_tree.open = !open;
			let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
			app.ui.update(0.0);
			app.ui.update(1000.0);
			let place = |app: &mut Tern| {
				let pane = app.tree.root;
				let shown = mounted(app) && app.ui.rendered(pane);
				let stage = app.ui.rect(app.stage.root()).raw();
				(shown.then(|| app.ui.rect(pane).raw().x), stage.x, stage.w)
			};
			let before = place(&mut app);

			let mut chrome = app.session.window_chrome().clone();
			chrome.files.open = open;
			chrome.files_tab = Some(FilesTab::Refs);
			app.session.land_window_chrome(chrome);
			app.render();
			app.ui.update(1000.0);
			assert_eq!(app.session.files.tab, FilesTab::Refs);
			let landed = place(&mut app);
			assert_ne!(landed, before);
			assert_eq!(landed.0.is_some(), open);
			for now in [1100.0, 2000.0] {
				app.ui.update(now);
				assert_eq!(place(&mut app), landed, "open: {open}, at {now} ms");
			}

			toggle(&mut app);
			app.ui.update(2000.0);
			assert!(app.tree.slide.is_some(), "a toggle still slides");
		}
	}
}
